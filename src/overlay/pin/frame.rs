//! A pin's geometry and pixels, free of Win32 so it can be tested directly: the anchored zoom, the
//! frame's slices, and where a pin lands.

#[cfg(test)]
pub(crate) use super::pixels::scale;
pub(crate) use super::pixels::{compose, margin, shadow_drop};
pub(crate) use super::steps::{
  OPACITIES, ZOOMS, opacity_after, opening_zoom, scaled_size, zoom_after,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bounds {
  pub(crate) left: i32,
  pub(crate) top: i32,
  pub(crate) right: i32,
  pub(crate) bottom: i32,
}

impl Bounds {
  fn intersects(self, other: Bounds) -> bool {
    self.left < other.right
      && other.left < self.right
      && self.top < other.bottom
      && other.top < self.bottom
  }
}

/// A rectangle in pixels: left, top, width, height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Area {
  pub(crate) x: i32,
  pub(crate) y: i32,
  pub(crate) width: i32,
  pub(crate) height: i32,
}

const fn area(x: i32, y: i32, width: i32, height: i32) -> Area {
  Area {
    x,
    y,
    width,
    height,
  }
}

/// One of the eight pieces of a pin's outline and shadow: `source` in the `template`, shown
/// stretched over `target` in the window. Along an edge every row (or column) is the same, so a
/// one-pixel strip stretched to any length draws it exactly and the frame never needs redrawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
  pub(crate) source: Area,
  pub(crate) target: Area,
}

/// The template's size: the frame of an image one pixel wide and just tall enough for every
/// edge's repeated row.
pub(crate) fn template_size(margin: i32) -> (u32, u32) {
  let m = margin.max(1);
  ((2 * m + 1) as u32, (2 * m + shadow_drop(m) + 1) as u32)
}

/// The template's pixels, premultiplied BGRA: `compose` around a transparent image.
pub(crate) fn template(margin: i32) -> Vec<u8> {
  let m = margin.max(1);
  let (width, height) = template_size(m);
  let image_height = height - 2 * m as u32;
  let image = vec![0u8; (image_height * 4) as usize];
  let mut pixels = vec![0u8; (width * height * 4) as usize];
  compose(&mut pixels, &image, 1, image_height, m);
  pixels
}

/// Where each template piece goes around an image of `width` × `height` placed at
/// (`margin`, `margin`) in its window: corners, then the top, side and bottom edges.
pub(crate) fn slices(margin: i32, width: i32, height: i32) -> [Piece; 8] {
  let m = margin.max(1);
  let (w, h) = (width.max(1), height.max(1));
  let drop = shadow_drop(m);
  // The template image is `drop + 1` tall; its bottom corners start right below it.
  let below = m + drop + 1;
  // Top corners reach `drop` rows down the image's sides, never past its bottom.
  let upper = m + drop.min(h);
  let side = h - drop.min(h);
  let piece = |source, target| Piece { source, target };
  [
    piece(area(0, 0, m, upper), area(0, 0, m, upper)),
    piece(area(m + 1, 0, m, upper), area(m + w, 0, m, upper)),
    piece(area(0, below, m, m), area(0, m + h, m, m)),
    piece(area(m + 1, below, m, m), area(m + w, m + h, m, m)),
    piece(area(m, 0, 1, m), area(m, 0, w, m)),
    piece(area(0, m + drop, m, 1), area(0, upper, m, side)),
    piece(area(m + 1, m + drop, m, 1), area(m + w, upper, m, side)),
    piece(area(m, below, 1, m), area(m, m + h, w, m)),
  ]
}

/// The window's size for a frame, given the size this frame's image needs, the size the zoom
/// heads to and the size last placed. While zooming the window only grows, straight to what the
/// target needs, so a zoom resizes it at most once at its start (zooming in) or once it settles
/// (zooming out). The taskbar jumps in front of a topmost window resized every frame; moves are
/// fine, so the window still follows the image's corner each frame.
pub(crate) fn window_size(
  frame: (i32, i32),
  target: (i32, i32),
  placed: Option<(i32, i32)>,
  zooming: bool,
) -> (i32, i32) {
  if !zooming {
    return frame;
  }
  let (width, height) = placed.unwrap_or(frame);
  (
    width.max(frame.0).max(target.0),
    height.max(frame.1).max(target.1),
  )
}

/// The part of a pin's rectangle its window shows: clipped to the screens' bounding box, and a
/// pixel short of any monitor it would cover entirely. Windows takes a topmost window covering a
/// monitor for a full-screen app and keeps raising the taskbar in front of it while it moves.
/// Clipped, a pin larger than the screen also stops moving its window while it zooms or drags.
pub(crate) fn shown(pin: Bounds, monitors: &[Bounds]) -> Bounds {
  let Some(screen) = monitors.iter().copied().reduce(|a, b| Bounds {
    left: a.left.min(b.left),
    top: a.top.min(b.top),
    right: a.right.max(b.right),
    bottom: a.bottom.max(b.bottom),
  }) else {
    return pin;
  };
  let mut shown = Bounds {
    left: pin.left.max(screen.left),
    top: pin.top.max(screen.top),
    right: pin.right.min(screen.right),
    bottom: pin.bottom.min(screen.bottom),
  };
  // Off every screen: left whole, for `rehome` to bring back.
  if shown.right - shown.left < 2 || shown.bottom - shown.top < 2 {
    return pin;
  }
  for monitor in monitors {
    let covers = shown.left <= monitor.left
      && shown.top <= monitor.top
      && shown.right >= monitor.right
      && shown.bottom >= monitor.bottom;
    if !covers {
      continue;
    }
    // The side that ends on this monitor, so nothing on a neighbor is cut. Trimming only
    // shrinks, so it never makes another monitor covered. A monitor with neighbors on all four
    // sides stays covered rather than hiding a row of a neighbor.
    if shown.bottom == monitor.bottom {
      shown.bottom -= 1;
    } else if shown.top == monitor.top {
      shown.top += 1;
    } else if shown.right == monitor.right {
      shown.right -= 1;
    } else if shown.left == monitor.left {
      shown.left += 1;
    }
  }
  shown
}

/// Where a window that no longer overlaps any monitor should move: fully inside the nearest
/// one. `None` when it still shows somewhere.
pub(crate) fn rehome(window: Bounds, monitors: &[Bounds]) -> Option<(i32, i32)> {
  if monitors.is_empty() || monitors.iter().any(|monitor| window.intersects(*monitor)) {
    return None;
  }
  let center = (
    (window.left + window.right) / 2,
    (window.top + window.bottom) / 2,
  );
  let distance = |monitor: &Bounds| {
    let dx = (monitor.left - center.0)
      .max(center.0 - monitor.right)
      .max(0) as i64;
    let dy = (monitor.top - center.1)
      .max(center.1 - monitor.bottom)
      .max(0) as i64;
    dx * dx + dy * dy
  };
  let nearest = monitors.iter().min_by_key(|monitor| distance(monitor))?;
  Some(inside(window, *nearest))
}

/// The window's top-left kept fully inside `monitor` (its top-left when it is larger).
pub(crate) fn inside(window: Bounds, monitor: Bounds) -> (i32, i32) {
  let (width, height) = (window.right - window.left, window.bottom - window.top);
  let clamp = |position: i32, low: i32, high: i32, size: i32| position.min(high - size).max(low);
  (
    clamp(window.left, monitor.left, monitor.right, width),
    clamp(window.top, monitor.top, monitor.bottom, height),
  )
}

/// A pin opened from a file: centered on the monitor.
pub(crate) fn centered(width: i32, height: i32, monitor: Bounds) -> (i32, i32) {
  let window = Bounds {
    left: monitor.left + (monitor.right - monitor.left - width) / 2,
    top: monitor.top + (monitor.bottom - monitor.top - height) / 2,
    right: 0,
    bottom: 0,
  };
  inside(
    Bounds {
      right: window.left + width,
      bottom: window.top + height,
      ..window
    },
    monitor,
  )
}
