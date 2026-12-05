//! Optional pixel lens for every selection overlay, owned by the selection window thread.
//!
//! The lens reads only the frozen capture and is painted after the scene and its cache, so
//! capture timing never changes and no export can contain it. Before a press the crosshair
//! marks the pixel a selection would start from. During a drag or resize it marks the last
//! selected pixel at the active edge or corner: right and bottom boundaries are exclusive,
//! so the marked pixel is the one the capture keeps, not the one past it.
//!
//! Like the toolbar, the lens takes the display scaling of the monitor under its focus: every
//! length and the zoom grow with it, so a 150% monitor shows the same capture pixels at the same
//! apparent size as a 100% one.
//!
//! This module holds the lens's state and geometry for every platform; Windows paints it with
//! GDI in `paint`.

use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::RECT;

#[cfg(windows)]
use crate::overlay::chrome::Renderer;
#[cfg(windows)]
use crate::overlay::gdi::layered::LayeredBitmap;
use crate::overlay::motion::Tween;
use crate::overlay::selection::controller::SelectionControllerState;
use crate::overlay::selection::label_rect::selection_label_bounds;
use crate::overlay::selection::{Handle, SelectionInteraction};
#[cfg(not(windows))]
use crate::screenshot::annotations::RECT;

#[cfg(not(windows))]
mod linux;
#[cfg(windows)]
mod paint;
#[cfg(windows)]
pub use paint::warm_up;

/// Odd scales keep the marked pixel exactly centered in the image. At 100% display scaling.
const ZOOM_LEVELS: [i32; 6] = [3, 5, 7, 9, 13, 17];
const DEFAULT_ZOOM_LEVEL: usize = 1;
const WHEEL_NOTCH: i32 = 120;
// Lengths below are physical pixels at 100% display scaling; `Metrics` scales them.
const IMAGE_SIZE: i32 = 125;
const PANEL_INSET: i32 = 5;
#[cfg(test)]
const LENS_SIZE: i32 = IMAGE_SIZE + PANEL_INSET * 2;
/// The Color Picker's row under the image: a swatch of the marked pixel and its HEX.
const SWATCH_ROW: i32 = 20;
const SWATCH_SIZE: i32 = 12;
/// Between the swatch and its HEX.
const SWATCH_GAP: i32 = 6;
/// Keeps the lens off the pointer and the active handle.
const POINTER_GAP: i32 = 24;
/// Room needed past a monitor edge before a flipped lens returns, so it cannot flicker there.
const EDGE_HYSTERESIS: i32 = 32;
const TICK_LENGTH: i32 = 12;
/// Below this scale grid lines would hide more of a pixel than they reveal.
const GRID_MIN_ZOOM: i32 = 5;
/// Concentric with the panel corner around it.
const IMAGE_RADIUS: f32 = 9.0;
const RISE: i32 = 4;
/// The largest display scaling the lens follows, as for the toolbar.
const MAX_SCALE: f32 = 5.0;
const FADE_IN: Duration = Duration::from_millis(140);
const FADE_OUT: Duration = Duration::from_millis(100);
const GLIDE: Duration = Duration::from_millis(120);

/// The lens's lengths in physical pixels at one display scaling.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Metrics {
  scale: f32,
  /// Odd, so every odd zoom centers the marked pixel.
  image: i32,
  inset: i32,
  swatch_row: i32,
  swatch_size: i32,
  swatch_gap: i32,
  pointer_gap: i32,
  hysteresis: i32,
  tick: i32,
  /// Width of the crosshair, grid and swatch ring lines.
  line: i32,
  radius: f32,
  rise: i32,
  zooms: [i32; ZOOM_LEVELS.len()],
}

/// The nearest odd whole number.
fn odd(value: f32) -> i32 {
  ((value - 1.0) / 2.0).round() as i32 * 2 + 1
}

impl Metrics {
  fn new(scale: f32) -> Self {
    let scale = if scale.is_finite() {
      scale.clamp(1.0, MAX_SCALE)
    } else {
      1.0
    };
    let px = |value: i32| (value as f32 * scale).round() as i32;
    // Rounding to odd could join two neighbouring levels; each stays at least one step apart.
    let mut zooms = ZOOM_LEVELS.map(|zoom| odd(zoom as f32 * scale));
    for index in 1..zooms.len() {
      zooms[index] = zooms[index].max(zooms[index - 1] + 2);
    }
    Self {
      scale,
      image: odd(IMAGE_SIZE as f32 * scale),
      inset: px(PANEL_INSET),
      swatch_row: px(SWATCH_ROW),
      swatch_size: px(SWATCH_SIZE),
      swatch_gap: px(SWATCH_GAP),
      pointer_gap: px(POINTER_GAP),
      hysteresis: px(EDGE_HYSTERESIS),
      tick: px(TICK_LENGTH),
      line: (scale.round() as i32).max(1),
      radius: IMAGE_RADIUS * scale,
      rise: px(RISE),
      zooms,
    }
  }

  fn lens(&self) -> i32 {
    self.image + self.inset * 2
  }

  /// Grid lines show from the level that is 5× at 100%.
  fn grid(&self, zoom: i32) -> bool {
    zoom as f32 >= (GRID_MIN_ZOOM - 1) as f32 * self.scale
  }

  /// Distinguishes cached layers; display scalings are a few fixed values per desktop.
  #[cfg(windows)]
  fn key(&self) -> u32 {
    self.scale.to_bits()
  }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Lens {
  pub focus: (i32, i32),
  pub rect: RECT,
  pub alpha: u8,
  /// Physical pixels per capture pixel.
  pub zoom: i32,
  /// The display scaling the lens is drawn at.
  pub scale: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Sides {
  x: i32,
  y: i32,
}

const BOTTOM_RIGHT: Sides = Sides { x: 1, y: 1 };

/// Toggle, placement and transition state for one selection.
pub(crate) struct Magnifier {
  enabled: bool,
  failed: bool,
  shown: bool,
  animating: bool,
  sides: Sides,
  placed: Option<(i32, i32, RECT, Metrics)>,
  fade: Tween,
  glide: Tween,
  glide_from: (i32, i32),
  zoom_level: usize,
  wheel_remainder: i32,
  lens: Option<Lens>,
  #[cfg(windows)]
  layers: Option<paint::Layers>,
  #[cfg(windows)]
  /// This overlay's copy of the process-wide lens panel ([`panel_pixels`]), and its scaling.
  panel: Option<(u32, LayeredBitmap)>,
  #[cfg(windows)]
  /// Direct2D chrome for the Color Picker's swatch row; the plain lens never creates it.
  chrome: Renderer,
  /// The Color Picker's lens, with its swatch and HEX row.
  swatch: bool,
}

impl Default for Magnifier {
  fn default() -> Self {
    Self::new(false)
  }
}

impl Magnifier {
  pub fn new(enabled: bool) -> Self {
    let now = Instant::now();
    Self {
      enabled,
      failed: false,
      shown: false,
      animating: false,
      sides: BOTTOM_RIGHT,
      placed: None,
      fade: Tween::new(0.0, FADE_IN, now),
      glide: Tween::new(0.0, GLIDE, now),
      glide_from: (0, 0),
      zoom_level: DEFAULT_ZOOM_LEVEL,
      wheel_remainder: 0,
      lens: None,
      #[cfg(windows)]
      layers: None,
      #[cfg(windows)]
      panel: None,
      #[cfg(windows)]
      chrome: Renderer::default(),
      swatch: false,
    }
  }

  /// The Color Picker's lens: always on, with the marked pixel's swatch and HEX under the image.
  pub fn picker() -> Self {
    Self {
      swatch: true,
      ..Self::new(true)
    }
  }

  fn size(&self, metrics: &Metrics) -> (i32, i32) {
    let lens = metrics.lens();
    (
      lens,
      lens + if self.swatch { metrics.swatch_row } else { 0 },
    )
  }

  pub fn toggle(&mut self) {
    self.enabled = !self.enabled;
  }

  /// A paint failure ends the lens for this selection rather than retrying every frame.
  #[cfg(windows)]
  pub fn turn_off(&mut self) {
    self.enabled = false;
    self.failed = true;
  }

  /// Applies a wheel movement to a visible lens, and reports whether it took the input.
  /// High-resolution wheels send partial notches, so the remainder carries over.
  pub fn wheel(&mut self, delta: i32) -> bool {
    if !self.shown {
      return false;
    }
    self.wheel_remainder += delta;
    let notches = self.wheel_remainder / WHEEL_NOTCH;
    self.wheel_remainder -= notches * WHEEL_NOTCH;
    let level = self.zoom_level as i32 + notches;
    self.zoom_level = level.clamp(0, ZOOM_LEVELS.len() as i32 - 1) as usize;
    true
  }

  /// True while a change could add, move or remove a lens.
  #[cfg(any(windows, test))]
  pub fn needs_update(&self) -> bool {
    self.enabled || self.lens.is_some() || self.animating
  }

  /// True until the last frame of a transition has been placed.
  pub fn animating(&self) -> bool {
    self.animating
  }

  pub fn lens(&self) -> Option<Lens> {
    self.lens.filter(|_| !self.failed)
  }

  /// Places the lens for this moment and returns the areas to repaint. `monitor_at` gives the
  /// bounds and display scaling of the monitor showing a point.
  pub fn update(
    &mut self,
    controller: &SelectionControllerState,
    monitor_at: impl FnOnce((i32, i32)) -> (RECT, f32),
    toolbar: Option<RECT>,
    now: Instant,
    animate: bool,
  ) -> [Option<RECT>; 2] {
    let previous = self.lens;
    let target = (self.enabled && !self.failed)
      .then(|| focus(controller))
      .flatten()
      .map(|focus| {
        let selection = selection_rect(controller);
        let label =
          selection.map(|rect| selection_label_bounds(rect, controller.width, controller.height));
        let obstacles = [label, toolbar];
        let (monitor, scale) = monitor_at(focus);
        let metrics = Metrics::new(scale);
        let (rect, sides) = place_sized(
          focus,
          self.sides,
          selection,
          &obstacles,
          monitor,
          self.size(&metrics),
          &metrics,
        );
        (focus, rect, sides, metrics)
      });

    let shown = target.is_some();
    if shown != self.shown {
      self.shown = shown;
      let duration = if shown { FADE_IN } else { FADE_OUT };
      let mut fade = Tween::new(self.fade.value(now), duration, now);
      fade.target(f32::from(u8::from(shown)), now, animate);
      self.fade = fade;
    }
    if let Some((focus, rect, sides, metrics)) = target {
      if sides != self.sides
        && animate
        && let Some(previous) = previous
      {
        self.glide_from = (previous.rect.left - rect.left, previous.rect.top - rect.top);
        let mut glide = Tween::new(1.0, GLIDE, now);
        glide.target(0.0, now, true);
        self.glide = glide;
      }
      self.sides = sides;
      self.placed = Some((focus.0, focus.1, rect, metrics));
    }

    let opacity = self.fade.value(now);
    self.animating = !self.failed && (self.fade.active(now) || self.glide.active(now));
    let glide = self.glide.value(now);
    self.lens =
      self
        .placed
        .filter(|_| opacity > 0.0 && !self.failed)
        .map(|(x, y, rect, metrics)| {
          let room_below = (controller.height - rect.bottom).max(0);
          let rise = (((1.0 - opacity) * metrics.rise as f32).round() as i32).min(room_below);
          let dx = (self.glide_from.0 as f32 * glide).round() as i32;
          let dy = (self.glide_from.1 as f32 * glide).round() as i32 + rise;
          Lens {
            focus: (x, y),
            rect: RECT {
              left: rect.left + dx,
              top: rect.top + dy,
              right: rect.right + dx,
              bottom: rect.bottom + dy,
            },
            alpha: (opacity * 255.0).round() as u8,
            zoom: metrics.zooms[self.zoom_level],
            scale: metrics.scale,
          }
        });
    if previous == self.lens && !self.animating {
      return [None, None];
    }
    [
      previous.map(|lens| lens.rect),
      self.lens.map(|lens| lens.rect),
    ]
  }
}

/// Uppercase HEX with `#`, as the Color Picker copies it.
pub(crate) fn hex(rgb: [u8; 3]) -> String {
  format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

/// Offset of the marked pixel's cell inside an image `size` wide.
fn center_cell(zoom: i32, size: i32) -> i32 {
  (size - zoom) / 2
}

pub(crate) fn selection_rect(controller: &SelectionControllerState) -> Option<RECT> {
  controller
    .interaction
    .get_current_rect(controller.width as f64, controller.height as f64)
    .map(|(x1, y1, x2, y2)| RECT {
      left: x1 as i32,
      top: y1 as i32,
      right: x2 as i32,
      bottom: y2 as i32,
    })
}

/// Overlay-local bounds of the monitor showing `point`, or the whole capture across a gap.
#[cfg(windows)]
pub(crate) fn monitor_at(controller: &SelectionControllerState, point: (i32, i32)) -> RECT {
  monitor_and_scale_at(controller, point).0
}

/// The physical zoom of each wheel level at a display scaling.
#[cfg(all(test, windows))]
pub(crate) fn zooms_at(scale: f32) -> [i32; ZOOM_LEVELS.len()] {
  Metrics::new(scale).zooms
}

/// [`monitor_at`] with that monitor's display scaling; 100% across a gap.
#[cfg(windows)]
pub(crate) fn monitor_and_scale_at(
  controller: &SelectionControllerState,
  point: (i32, i32),
) -> (RECT, f32) {
  let monitors = crate::monitors::list_monitors()
    .into_iter()
    .map(|monitor| overlay_monitor(controller, &monitor));
  monitor_and_scale_in(monitors, controller, point)
}

/// A monitor's overlay-local bounds and display scaling.
pub(crate) fn overlay_monitor(
  controller: &SelectionControllerState,
  monitor: &crate::monitors::MonitorInfo,
) -> (RECT, f32) {
  (
    RECT {
      left: monitor.x - controller.vd_offset_x,
      top: monitor.y - controller.vd_offset_y,
      right: monitor.x - controller.vd_offset_x + monitor.width as i32,
      bottom: monitor.y - controller.vd_offset_y + monitor.height as i32,
    },
    monitor.dpi_scale as f32,
  )
}

/// [`monitor_and_scale_at`] among already listed `monitors`.
pub(crate) fn monitor_and_scale_in(
  monitors: impl Iterator<Item = (RECT, f32)>,
  controller: &SelectionControllerState,
  point: (i32, i32),
) -> (RECT, f32) {
  containing_monitor(monitors, point).unwrap_or((
    RECT {
      left: 0,
      top: 0,
      right: controller.width,
      bottom: controller.height,
    },
    1.0,
  ))
}

fn containing_monitor<T>(
  monitors: impl Iterator<Item = (RECT, T)>,
  point: (i32, i32),
) -> Option<(RECT, T)> {
  monitors.into_iter().find(|(monitor, _)| {
    point.0 >= monitor.left
      && point.1 >= monitor.top
      && point.0 < monitor.right
      && point.1 < monitor.bottom
  })
}

/// The pixel to magnify, or `None` once a finished selection is being moved, edited or annotated.
pub(crate) fn focus(controller: &SelectionControllerState) -> Option<(i32, i32)> {
  let (x, y) = match &controller.interaction {
    SelectionInteraction::Idle { .. } | SelectionInteraction::PendingDecision { .. } => (
      controller.cursor_pos.0.floor() as i32,
      controller.cursor_pos.1.floor() as i32,
    ),
    SelectionInteraction::FreeDraw { start, current } => (
      drawn_edge(start.0, current.0),
      drawn_edge(start.1, current.1),
    ),
    SelectionInteraction::Confirmed {
      rect,
      moving: None,
      resizing: Some((handle, _)),
      ..
    } => {
      // Follow the crop boundary, not the pointer, which may have grabbed the handle off-center.
      let left = rect.x.floor() as i32;
      let top = rect.y.floor() as i32;
      let right = (rect.x + rect.w).floor() as i32 - 1;
      let bottom = (rect.y + rect.h).floor() as i32 - 1;
      let along_x = (controller.cursor_pos.0.floor() as i32).clamp(left, right.max(left));
      let along_y = (controller.cursor_pos.1.floor() as i32).clamp(top, bottom.max(top));
      match handle {
        Handle::N => (along_x, top),
        Handle::S => (along_x, bottom),
        Handle::W => (left, along_y),
        Handle::E => (right, along_y),
        Handle::NW => (left, top),
        Handle::NE => (right, top),
        Handle::SW => (left, bottom),
        Handle::SE => (right, bottom),
      }
    },
    _ => return None,
  };
  Some((
    x.clamp(0, (controller.width - 1).max(0)),
    y.clamp(0, (controller.height - 1).max(0)),
  ))
}

/// A drag toward higher coordinates ends on the exclusive boundary; the other way ends on a
/// selected pixel.
fn drawn_edge(start: f64, current: f64) -> i32 {
  let edge = current.floor() as i32;
  if current > start { edge - 1 } else { edge }
}

fn overlap(a: RECT, b: RECT) -> i64 {
  let width = i64::from(a.right.min(b.right) - a.left.max(b.left)).max(0);
  let height = i64::from(a.bottom.min(b.bottom) - a.top.max(b.top)).max(0);
  width * height
}

fn start(focus: i32, side: i32, size: i32, gap: i32) -> i32 {
  if side > 0 {
    focus + gap
  } else {
    focus - gap - size
  }
}

fn fits(focus: i32, side: i32, low: i32, high: i32, size: i32, gap: i32) -> bool {
  let start = start(focus, side, size, gap);
  start >= low && start + size <= high
}

/// Before a selection the lens rests after the pointer, and only an edge moves it.
fn resting_side(side: i32, focus: i32, low: i32, high: i32, size: i32, metrics: &Metrics) -> i32 {
  let gap = metrics.pointer_gap;
  if side > 0 {
    if fits(focus, 1, low, high, size, gap) {
      1
    } else {
      -1
    }
  } else if fits(focus, 1, low, high - metrics.hysteresis, size, gap)
    || !fits(focus, -1, low, high, size, gap)
  {
    1
  } else {
    -1
  }
}

/// Which way points out of the selection on this axis, if the focus is on one of its edges.
fn outward_side(focus: i32, low: i32, high: i32, current: i32) -> i32 {
  if focus >= high - 1 {
    1
  } else if focus <= low {
    -1
  } else {
    current
  }
}

/// Keeps a steady side so the lens is predictable, and leaves it only for an edge or obstacle.
#[cfg(test)]
fn place(
  focus: (i32, i32),
  sides: Sides,
  selection: Option<RECT>,
  obstacles: &[Option<RECT>],
  monitor: RECT,
) -> (RECT, Sides) {
  place_sized(
    focus,
    sides,
    selection,
    obstacles,
    monitor,
    (LENS_SIZE, LENS_SIZE),
    &Metrics::new(1.0),
  )
}

fn place_sized(
  focus: (i32, i32),
  sides: Sides,
  selection: Option<RECT>,
  obstacles: &[Option<RECT>],
  monitor: RECT,
  size: (i32, i32),
  metrics: &Metrics,
) -> (RECT, Sides) {
  let gap = metrics.pointer_gap;
  let wanted = match selection {
    Some(selection) => Sides {
      x: outward_side(focus.0, selection.left, selection.right, sides.x),
      y: outward_side(focus.1, selection.top, selection.bottom, sides.y),
    },
    None => Sides {
      x: resting_side(
        sides.x,
        focus.0,
        monitor.left,
        monitor.right,
        size.0,
        metrics,
      ),
      y: resting_side(
        sides.y,
        focus.1,
        monitor.top,
        monitor.bottom,
        size.1,
        metrics,
      ),
    },
  };
  let rect_for = |sides: Sides| {
    let left = start(focus.0, sides.x, size.0, gap);
    let top = start(focus.1, sides.y, size.1, gap);
    RECT {
      left,
      top,
      right: left + size.0,
      bottom: top + size.1,
    }
  };
  let on_monitor = |sides: Sides| {
    fits(focus.0, sides.x, monitor.left, monitor.right, size.0, gap)
      && fits(focus.1, sides.y, monitor.top, monitor.bottom, size.1, gap)
  };
  let clear = |sides: Sides| {
    obstacles
      .iter()
      .flatten()
      .all(|obstacle| overlap(rect_for(sides), *obstacle) == 0)
  };
  let candidates = [
    wanted,
    Sides {
      x: wanted.x,
      y: -wanted.y,
    },
    Sides {
      x: -wanted.x,
      y: wanted.y,
    },
    Sides {
      x: -wanted.x,
      y: -wanted.y,
    },
  ];
  if let Some(sides) = candidates
    .into_iter()
    .find(|sides| on_monitor(*sides) && clear(*sides))
    .or_else(|| candidates.into_iter().find(|sides| on_monitor(*sides)))
  {
    return (rect_for(sides), sides);
  }
  // A monitor too small for any side still keeps the lens as close to it as possible.
  let rect = rect_for(wanted);
  let left = rect
    .left
    .clamp(monitor.left, (monitor.right - size.0).max(monitor.left));
  let top = rect
    .top
    .clamp(monitor.top, (monitor.bottom - size.1).max(monitor.top));
  (
    RECT {
      left,
      top,
      right: left + size.0,
      bottom: top + size.1,
    },
    wanted,
  )
}

#[derive(Debug, PartialEq)]
struct SourceClip {
  source: RECT,
  image_x: i32,
  image_y: i32,
}

/// The part of the sampled square inside the capture. The focus stays centered, so a lens at a
/// desktop edge shows empty space rather than sliding its crosshair. Cells cut by the image
/// edge are clipped when painted. `size` is the image's width.
fn source_clip(
  focus: (i32, i32),
  width: i32,
  height: i32,
  zoom: i32,
  size: i32,
) -> Option<SourceClip> {
  let reach = size / 2 / zoom + 1;
  let source = RECT {
    left: (focus.0 - reach).max(0),
    top: (focus.1 - reach).max(0),
    right: (focus.0 + reach + 1).min(width),
    bottom: (focus.1 + reach + 1).min(height),
  };
  (source.right > source.left && source.bottom > source.top).then_some(SourceClip {
    image_x: center_cell(zoom, size) + (source.left - focus.0) * zoom,
    image_y: center_cell(zoom, size) + (source.top - focus.1) * zoom,
    source,
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::overlay::selection::Rect;

  pub(super) const ZOOM: i32 = 5;
  #[cfg(windows)]
  pub(super) const SOURCE_PIXELS: i32 = 25;

  pub(super) const DESKTOP: RECT = RECT {
    left: 0,
    top: 0,
    right: 1920,
    bottom: 1080,
  };

  pub(super) fn controller(interaction: SelectionInteraction) -> SelectionControllerState {
    let mut controller = SelectionControllerState::new(1920, 1080, 0, 0);
    controller.interaction = interaction;
    controller
  }

  pub(super) fn resizing(handle: Handle, cursor: (f64, f64)) -> SelectionControllerState {
    let rect = Rect {
      x: 100.0,
      y: 200.0,
      w: 300.0,
      h: 150.0,
    };
    let mut controller = controller(SelectionInteraction::Confirmed {
      rect,
      from_snap: false,
      moving: None,
      resizing: Some((handle, rect)),
    });
    controller.cursor_pos = cursor;
    controller
  }

  #[test]
  fn focus_marks_the_last_selected_pixel_in_either_drag_direction() {
    let forward = controller(SelectionInteraction::FreeDraw {
      start: (10.0, 20.0),
      current: (110.0, 220.0),
    });
    assert_eq!(focus(&forward), Some((109, 219)));
    let reversed = controller(SelectionInteraction::FreeDraw {
      start: (110.0, 220.0),
      current: (10.0, 20.0),
    });
    assert_eq!(focus(&reversed), Some((10, 20)));
  }

  #[test]
  fn focus_follows_the_crop_boundary_for_every_handle_despite_pointer_offset() {
    let cursor = (103.0, 197.0);
    for (handle, expected) in [
      (Handle::NW, (100, 200)),
      (Handle::NE, (399, 200)),
      (Handle::SW, (100, 349)),
      (Handle::SE, (399, 349)),
      (Handle::N, (103, 200)),
      (Handle::S, (103, 349)),
      (Handle::W, (100, 200)),
      (Handle::E, (399, 200)),
    ] {
      assert_eq!(
        focus(&resizing(handle, cursor)),
        Some(expected),
        "{handle:?}"
      );
    }
  }

  #[test]
  fn focus_is_the_pointer_pixel_before_a_selection_starts() {
    for interaction in [
      SelectionInteraction::Idle {
        snapped_window: None,
      },
      SelectionInteraction::PendingDecision {
        press_pos: (640.0, 360.0),
        snapped_window: None,
      },
    ] {
      let mut controller = controller(interaction);
      controller.cursor_pos = (640.0, 360.0);
      assert_eq!(focus(&controller), Some((640, 360)));
      controller.cursor_pos = (5000.0, -10.0);
      assert_eq!(focus(&controller), Some((1919, 0)));
    }
  }

  #[test]
  fn monitor_lookup_uses_the_monitor_under_the_point_and_reports_gaps() {
    let left = RECT {
      left: 0,
      top: 300,
      right: 1280,
      bottom: 1020,
    };
    let right = RECT {
      left: 1280,
      top: 0,
      right: 3200,
      bottom: 1080,
    };
    let monitors = || [(left, 1.0), (right, 1.5)].into_iter();
    assert_eq!(
      containing_monitor(monitors(), (1279, 400)),
      Some((left, 1.0))
    );
    assert_eq!(
      containing_monitor(monitors(), (1280, 10)),
      Some((right, 1.5))
    );
    assert_eq!(containing_monitor(monitors(), (10, 10)), None);
  }

  #[test]
  fn focus_stays_inside_the_capture_and_hides_outside_selection_adjustment() {
    let edge = controller(SelectionInteraction::FreeDraw {
      start: (1000.0, 500.0),
      current: (5000.0, -40.0),
    });
    assert_eq!(focus(&edge), Some((1919, 0)));
    let rect = Rect {
      x: 10.0,
      y: 10.0,
      w: 50.0,
      h: 50.0,
    };
    for interaction in [
      SelectionInteraction::Confirmed {
        rect,
        from_snap: false,
        moving: None,
        resizing: None,
      },
      SelectionInteraction::Confirmed {
        rect,
        from_snap: false,
        moving: Some((1.0, 1.0)),
        resizing: None,
      },
    ] {
      assert_eq!(focus(&controller(interaction)), None);
    }
  }

  #[test]
  fn lens_rests_bottom_right_and_flips_only_at_monitor_edges() {
    let at = |focus| place(focus, BOTTOM_RIGHT, None, &[], DESKTOP);
    let (rect, sides) = at((960, 540));
    assert_eq!(sides, BOTTOM_RIGHT);
    assert_eq!(
      (rect.left, rect.top),
      (960 + POINTER_GAP, 540 + POINTER_GAP)
    );
    for (focus, expected) in [
      ((1915, 500), Sides { x: -1, y: 1 }),
      ((500, 1075), Sides { x: 1, y: -1 }),
      ((1915, 1075), Sides { x: -1, y: -1 }),
    ] {
      let (rect, sides) = at(focus);
      assert_eq!(sides, expected, "{focus:?}");
      assert!(rect.left >= 0 && rect.top >= 0 && rect.right <= 1920 && rect.bottom <= 1080);
    }
  }

  #[test]
  fn flipped_lens_needs_clear_room_before_returning() {
    let flipped = Sides { x: -1, y: 1 };
    let limit = 1920 - POINTER_GAP - LENS_SIZE;
    assert_eq!(
      place((limit - 1, 500), flipped, None, &[], DESKTOP).1,
      flipped
    );
    assert_eq!(
      place((limit - EDGE_HYSTERESIS, 500), flipped, None, &[], DESKTOP).1,
      BOTTOM_RIGHT
    );
  }

  #[test]
  fn lens_sits_outside_the_selection_in_every_drag_direction() {
    let selection = RECT {
      left: 500,
      top: 400,
      right: 900,
      bottom: 700,
    };
    for (focus, expected) in [
      ((899, 699), Sides { x: 1, y: 1 }),
      ((500, 400), Sides { x: -1, y: -1 }),
      ((899, 400), Sides { x: 1, y: -1 }),
      ((500, 699), Sides { x: -1, y: 1 }),
    ] {
      let (rect, sides) = place(focus, BOTTOM_RIGHT, Some(selection), &[], DESKTOP);
      assert_eq!(sides, expected, "{focus:?}");
      assert_eq!(overlap(rect, selection), 0, "{focus:?}");
    }
    // An edge handle only decides its own axis.
    let edge = Sides { x: -1, y: 1 };
    assert_eq!(
      place((700, 400), edge, Some(selection), &[], DESKTOP).1,
      Sides { x: -1, y: -1 }
    );
  }

  #[test]
  fn lens_moves_off_the_toolbar_and_a_covered_edge_wins_over_outward() {
    let selection = RECT {
      left: 500,
      top: 400,
      right: 900,
      bottom: 700,
    };
    let toolbar = RECT {
      left: 700,
      top: 710,
      right: 1300,
      bottom: 900,
    };
    let (rect, _) = place(
      (899, 699),
      BOTTOM_RIGHT,
      Some(selection),
      &[Some(toolbar)],
      DESKTOP,
    );
    assert_eq!(overlap(rect, toolbar), 0);
    let (rect, sides) = place((1915, 1075), BOTTOM_RIGHT, Some(selection), &[], DESKTOP);
    assert_eq!(sides, Sides { x: -1, y: -1 });
    assert!(rect.right <= 1920 && rect.bottom <= 1080);
  }

  #[test]
  fn monitor_smaller_than_the_lens_keeps_it_at_the_monitor() {
    let tiny = RECT {
      left: 10,
      top: 10,
      right: 60,
      bottom: 60,
    };
    let (rect, _) = place((20, 20), BOTTOM_RIGHT, None, &[], tiny);
    assert_eq!((rect.left, rect.top), (10, 10));
  }

  #[test]
  fn source_clip_keeps_the_focus_centered_at_desktop_edges() {
    assert_eq!(
      source_clip((0, 0), 100, 100, ZOOM, IMAGE_SIZE),
      Some(SourceClip {
        source: RECT {
          left: 0,
          top: 0,
          right: 14,
          bottom: 14,
        },
        image_x: 12 * ZOOM,
        image_y: 12 * ZOOM,
      })
    );
    assert_eq!(
      source_clip((99, 50), 100, 100, ZOOM, IMAGE_SIZE)
        .map(|clip| (clip.source.right, clip.image_x)),
      Some((100, -ZOOM))
    );
    assert_eq!(source_clip((500, 500), 100, 100, ZOOM, IMAGE_SIZE), None);
  }

  pub(super) fn drawing(current: (f64, f64)) -> SelectionControllerState {
    controller(SelectionInteraction::FreeDraw {
      start: (100.0, 100.0),
      current,
    })
  }

  pub(super) fn hover(cursor: (f64, f64)) -> SelectionControllerState {
    let mut controller = controller(SelectionInteraction::Idle {
      snapped_window: None,
    });
    controller.cursor_pos = cursor;
    controller
  }

  pub(super) fn step(
    magnifier: &mut Magnifier,
    controller: &SelectionControllerState,
    now: Instant,
    animate: bool,
  ) -> [Option<RECT>; 2] {
    magnifier.update(controller, |_| (DESKTOP, 1.0), None, now, animate)
  }

  #[test]
  fn update_reports_old_and_new_areas_and_clears_when_turned_off() {
    let now = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let [old, new] = step(&mut magnifier, &drawing((300.0, 300.0)), now, false);
    assert!(old.is_none() && new.is_some());
    assert_eq!(
      step(&mut magnifier, &drawing((300.0, 300.0)), now, false),
      [None, None],
      "an unchanged lens repaints nothing"
    );
    let [moved_from, moved_to] = step(&mut magnifier, &drawing((340.0, 300.0)), now, false);
    assert_eq!(moved_from, new);
    assert!(moved_to.is_some());

    magnifier.toggle();
    let [cleared, none] = step(&mut magnifier, &drawing((340.0, 300.0)), now, false);
    assert_eq!(cleared, moved_to);
    assert!(none.is_none());
    assert!(magnifier.lens().is_none());
    assert!(!magnifier.needs_update());
  }

  #[test]
  fn disabled_magnifier_never_places_a_lens() {
    let mut magnifier = Magnifier::new(false);
    let now = Instant::now();
    assert_eq!(
      step(&mut magnifier, &drawing((300.0, 300.0)), now, true),
      [None, None]
    );
    assert!(magnifier.lens().is_none());
    assert!(!magnifier.animating());
  }

  #[test]
  fn lens_fades_and_rises_in_then_settles_exactly() {
    let start = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let hovering = hover((600.0, 400.0));
    step(&mut magnifier, &hovering, start, true);
    assert!(magnifier.animating());
    assert!(
      magnifier.lens().is_none(),
      "the first frame is fully transparent"
    );

    let halfway = start + FADE_IN / 2;
    step(&mut magnifier, &hovering, halfway, true);
    let lens = magnifier.lens().expect("visible while fading");
    assert!(lens.alpha > 0 && lens.alpha < u8::MAX);
    let settled_top = 400 + POINTER_GAP;
    assert!(lens.rect.top > settled_top && lens.rect.top <= settled_top + RISE);

    step(&mut magnifier, &hovering, start + FADE_IN, true);
    let lens = magnifier.lens().expect("settled");
    assert_eq!((lens.alpha, lens.rect.top), (u8::MAX, settled_top));
    assert!(
      !magnifier.animating(),
      "the clock stops after the last frame"
    );
  }

  #[test]
  fn lens_fades_out_where_it_was_and_then_clears() {
    let start = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let hovering = hover((600.0, 400.0));
    step(&mut magnifier, &hovering, start, false);
    let shown = magnifier.lens().expect("shown");
    magnifier.toggle();
    step(&mut magnifier, &hovering, start, true);
    step(&mut magnifier, &hovering, start + FADE_OUT / 2, true);
    let fading = magnifier.lens().expect("still fading");
    assert!(fading.alpha < u8::MAX);
    assert_eq!(fading.focus, shown.focus);
    assert!(magnifier.needs_update());

    let [cleared, none] = step(&mut magnifier, &hovering, start + FADE_OUT, true);
    assert_eq!(cleared, Some(fading.rect));
    assert!(none.is_none());
    assert!(!magnifier.needs_update());
  }

  #[test]
  fn reversing_midway_continues_from_the_current_opacity() {
    let start = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let hovering = hover((600.0, 400.0));
    step(&mut magnifier, &hovering, start, true);
    let halfway = start + FADE_IN / 2;
    step(&mut magnifier, &hovering, halfway, true);
    let alpha = magnifier.lens().expect("fading in").alpha;
    magnifier.toggle();
    step(&mut magnifier, &hovering, halfway, true);
    assert_eq!(magnifier.lens().expect("no jump").alpha, alpha);
  }

  #[test]
  fn crossing_a_monitor_edge_glides_instead_of_jumping() {
    let start = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let edge = 1920 - POINTER_GAP - LENS_SIZE;
    step(&mut magnifier, &hover((edge as f64, 400.0)), start, false);
    let before = magnifier.lens().expect("shown").rect.left;

    let past = hover(((edge + 1) as f64, 400.0));
    step(&mut magnifier, &past, start, true);
    assert_eq!(magnifier.lens().expect("gliding").rect.left, before);
    assert!(magnifier.animating());

    step(&mut magnifier, &past, start + GLIDE / 2, true);
    let settled = edge + 1 - POINTER_GAP - LENS_SIZE;
    let middle = magnifier.lens().expect("gliding").rect.left;
    assert!(middle < before && middle > settled);

    step(&mut magnifier, &past, start + GLIDE, true);
    assert_eq!(magnifier.lens().expect("settled").rect.left, settled);
    assert!(!magnifier.animating());
  }

  #[test]
  fn animations_off_means_the_lens_appears_and_flips_at_once() {
    let now = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let edge = 1920 - POINTER_GAP - LENS_SIZE;
    step(&mut magnifier, &hover((edge as f64, 400.0)), now, false);
    assert_eq!(magnifier.lens().expect("instant").alpha, u8::MAX);
    assert!(!magnifier.animating());
    step(
      &mut magnifier,
      &hover(((edge + 1) as f64, 400.0)),
      now,
      false,
    );
    assert_eq!(
      magnifier.lens().expect("instant").rect.left,
      edge + 1 - POINTER_GAP - LENS_SIZE
    );
    assert!(!magnifier.animating());
  }

  /// At 100% every length is the one the lens was designed at, so it looks exactly as before.
  #[test]
  fn metrics_at_100_percent_are_the_design_lengths() {
    let metrics = Metrics::new(1.0);
    assert_eq!(metrics.zooms, ZOOM_LEVELS);
    assert_eq!(
      (metrics.image, metrics.inset, metrics.lens()),
      (IMAGE_SIZE, PANEL_INSET, LENS_SIZE)
    );
    assert_eq!(
      (metrics.swatch_row, metrics.pointer_gap, metrics.line),
      (SWATCH_ROW, POINTER_GAP, 1)
    );
    for nonsense in [f32::NAN, 0.5, -1.0] {
      assert_eq!(Metrics::new(nonsense), metrics, "{nonsense}");
    }
    assert_eq!(Metrics::new(9.0), Metrics::new(MAX_SCALE));
  }

  /// A scaled lens shows the same capture pixels, each as many physical pixels larger.
  #[test]
  fn scaled_lenses_keep_every_zoom_odd_distinct_and_centered() {
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 5.0] {
      let metrics = Metrics::new(scale);
      assert_eq!(metrics.image % 2, 1, "{scale}");
      assert!(
        (metrics.lens() as f32 - LENS_SIZE as f32 * scale).abs() <= 2.0,
        "{scale}"
      );
      for pair in metrics.zooms.windows(2) {
        assert!(pair[1] > pair[0], "{scale}: {:?}", metrics.zooms);
      }
      for (zoom, base) in metrics.zooms.into_iter().zip(ZOOM_LEVELS) {
        assert_eq!(zoom % 2, 1, "{scale}");
        assert!(
          (zoom as f32 - base as f32 * scale).abs() <= 1.5,
          "{scale}: {zoom} for {base}"
        );
        assert_eq!(center_cell(zoom, metrics.image) * 2 + zoom, metrics.image);
        let clip = source_clip((500, 500), 1000, 1000, zoom, metrics.image).expect("inside");
        assert!(clip.image_x <= 0, "{scale} {zoom}");
        let width = clip.source.right - clip.source.left;
        assert!(
          clip.image_x + width * zoom >= metrics.image,
          "{scale} {zoom}"
        );
      }
      // The grid starts at the level that is 5× at 100%.
      assert!(!metrics.grid(metrics.zooms[0]), "{scale}");
      assert!(metrics.grid(metrics.zooms[1]), "{scale}");
    }
    assert_eq!(Metrics::new(1.5).zooms, [5, 7, 11, 13, 19, 25]);
    assert_eq!(Metrics::new(2.0).zooms, [7, 11, 15, 19, 27, 35]);
  }

  #[test]
  fn the_lens_takes_the_scaling_of_the_monitor_under_its_focus() {
    let now = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let left = RECT {
      left: 0,
      top: 0,
      right: 960,
      bottom: 1080,
    };
    let right = RECT {
      left: 960,
      top: 0,
      right: 1920,
      bottom: 1080,
    };
    let monitor = |point: (i32, i32)| {
      if point.0 < 960 {
        (left, 1.0)
      } else {
        (right, 2.0)
      }
    };
    magnifier.update(&hover((300.0, 300.0)), monitor, None, now, false);
    let lens = magnifier.lens().expect("on the 100% monitor");
    assert_eq!((lens.scale, lens.zoom), (1.0, 5));
    assert_eq!(lens.rect.right - lens.rect.left, LENS_SIZE);
    assert_eq!(lens.rect.left, 300 + POINTER_GAP);

    let [old, new] = magnifier.update(&hover((1300.0, 300.0)), monitor, None, now, false);
    assert_eq!(old, Some(lens.rect));
    let scaled = magnifier.lens().expect("on the 200% monitor");
    let metrics = Metrics::new(2.0);
    assert_eq!(new, Some(scaled.rect));
    assert_eq!((scaled.scale, scaled.zoom), (2.0, metrics.zooms[1]));
    assert_eq!(scaled.rect.right - scaled.rect.left, metrics.lens());
    assert_eq!(scaled.rect.left, 1300 + 2 * POINTER_GAP);
    // The wheel steps through the scaled levels.
    magnifier.wheel(WHEEL_NOTCH);
    magnifier.update(&hover((1300.0, 300.0)), monitor, None, now, false);
    assert_eq!(magnifier.lens().expect("zoomed").zoom, metrics.zooms[2]);
  }

  #[test]
  fn every_zoom_keeps_the_marked_pixel_centered_and_the_image_filled() {
    for zoom in ZOOM_LEVELS {
      assert_eq!(zoom % 2, 1);
      let center = center_cell(zoom, IMAGE_SIZE) * 2 + zoom;
      assert_eq!(center, IMAGE_SIZE, "{zoom}");
      let clip = source_clip((500, 500), 1000, 1000, zoom, IMAGE_SIZE).expect("inside the capture");
      assert!(clip.image_x <= 0 && clip.image_y <= 0, "{zoom}");
      let width = clip.source.right - clip.source.left;
      assert!(clip.image_x + width * zoom >= IMAGE_SIZE, "{zoom}");
    }
  }

  #[test]
  fn wheel_steps_through_levels_and_stops_at_each_end() {
    let now = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let hovering = hover((600.0, 400.0));
    assert!(
      !magnifier.wheel(WHEEL_NOTCH),
      "no lens yet, so the wheel stays free"
    );
    step(&mut magnifier, &hovering, now, false);
    assert_eq!(magnifier.lens().expect("shown").zoom, 5);

    assert!(magnifier.wheel(WHEEL_NOTCH));
    let [old, new] = step(&mut magnifier, &hovering, now, false);
    assert!(
      old.is_some() && new.is_some(),
      "a new zoom repaints the lens"
    );
    assert_eq!(magnifier.lens().expect("shown").zoom, 7);

    for _ in 0..20 {
      assert!(magnifier.wheel(WHEEL_NOTCH));
    }
    step(&mut magnifier, &hovering, now, false);
    assert_eq!(magnifier.lens().expect("shown").zoom, 17);
    for _ in 0..20 {
      magnifier.wheel(-WHEEL_NOTCH);
    }
    step(&mut magnifier, &hovering, now, false);
    assert_eq!(magnifier.lens().expect("shown").zoom, 3);
  }

  #[test]
  fn high_resolution_wheels_add_up_to_a_notch() {
    let now = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let hovering = hover((600.0, 400.0));
    step(&mut magnifier, &hovering, now, false);
    magnifier.wheel(40);
    magnifier.wheel(40);
    step(&mut magnifier, &hovering, now, false);
    assert_eq!(magnifier.lens().expect("shown").zoom, 5);
    magnifier.wheel(40);
    step(&mut magnifier, &hovering, now, false);
    assert_eq!(magnifier.lens().expect("shown").zoom, 7);
  }
}
