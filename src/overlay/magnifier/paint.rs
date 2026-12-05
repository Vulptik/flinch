//! The lens painted with GDI over the selection overlay, from the state in the parent module.

use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
  AC_SRC_ALPHA, AC_SRC_OVER, AlphaBlend, BLENDFUNCTION, COLORONCOLOR, CreateSolidBrush,
  DeleteObject, FillRect, HDC, SRCCOPY, STRETCH_BLT_MODE, SetStretchBltMode, StretchBlt,
};

use super::*;
use crate::error::ErrorExt;
use crate::overlay::chrome::{Renderer, Scene};
use crate::overlay::gdi::bitmap::ScreenshotBitmap;
use crate::overlay::gdi::layered::LayeredBitmap;
use crate::overlay::theme;

const SWATCH_LABEL: crate::overlay::chrome::TextStyle = crate::overlay::chrome::TextStyle::DETAILS;
const GRID_ALPHA: u8 = 34;

const OUTSIDE_COLOR: COLORREF = theme::colorref(theme::SURFACE);
const CROSSHAIR_COLOR: COLORREF = theme::colorref(theme::ACCENT);
const CROSSHAIR_OUTLINE: COLORREF = COLORREF(0x0000_0000);

pub(super) struct Layers {
  image: ScreenshotBitmap,
  overlay: ScreenshotBitmap,
  zoom: i32,
  size: i32,
}

impl Magnifier {
  /// Paints the lens over the finished scene.
  ///
  /// A translucent frame must not land on pixels that were not restored first, or it would
  /// build up. A transition invalidates the whole lens every tick, so the next frame covers it.
  pub fn paint(
    &mut self,
    dc: HDC,
    shot_dc: HDC,
    capture_width: i32,
    capture_height: i32,
    damage: RECT,
  ) -> Result<(), String> {
    let Some(lens) = self.lens() else {
      return Ok(());
    };
    if lens.alpha < u8::MAX && !contains(damage, lens.rect) {
      return Ok(());
    }
    let metrics = Metrics::new(lens.scale);
    if self.swatch {
      let mut scene = Scene::scaled(metrics.scale).map_err(|error| error.to_rich_string())?;
      scene
        .panel(lens.rect)
        .map_err(|error| error.to_rich_string())?;
      let color = pixel_color(shot_dc, lens.focus)?;
      let label = hex(color);
      let width = self
        .chrome
        .measure_text(&label, SWATCH_LABEL.scaled(metrics.scale))
        .map_err(|error| error.to_rich_string())?;
      swatch_row(&mut scene, lens.rect, color, &label, width, &metrics)
        .map_err(|error| error.to_rich_string())?;
      self
        .chrome
        .render_with_opacity(dc, lens.rect, &scene, lens.alpha)
        .map_err(|error| error.to_rich_string())?;
    } else {
      self.paint_panel(dc, lens, &metrics)?;
    }
    if self
      .layers
      .as_ref()
      .is_none_or(|layers| layers.zoom != lens.zoom || layers.size != metrics.image)
    {
      self.layers = Some(Layers::new(lens.zoom, &metrics)?);
    }
    let Some(layers) = &self.layers else {
      return Err("Magnifier layers unavailable".into());
    };
    // SAFETY: the layer and shot DCs are live memory DCs owned by this overlay thread.
    unsafe {
      compose(
        layers,
        shot_dc,
        capture_width,
        capture_height,
        lens.focus,
        &metrics,
      )
    }?;
    let blend = BLENDFUNCTION {
      BlendOp: AC_SRC_OVER as u8,
      BlendFlags: 0,
      SourceConstantAlpha: lens.alpha,
      AlphaFormat: 0,
    };
    // SAFETY: both DCs are live and the source rectangle is the whole image layer.
    let blended = unsafe {
      AlphaBlend(
        dc,
        lens.rect.left + metrics.inset,
        lens.rect.top + metrics.inset,
        metrics.image,
        metrics.image,
        layers.image.dc,
        0,
        0,
        metrics.image,
        metrics.image,
        blend,
      )
    };
    if !blended.as_bool() {
      return Err("Magnifier blending failed".into());
    }
    Ok(())
  }
}

impl Magnifier {
  /// The plain lens's panel: the same pixels and blend Direct2D chrome would produce, copied from
  /// the process-wide render, so an overlay never sets up Direct2D before its first frame.
  fn paint_panel(&mut self, dc: HDC, lens: Lens, metrics: &Metrics) -> Result<(), String> {
    let size = metrics.lens();
    if self
      .panel
      .as_ref()
      .is_none_or(|(key, _)| *key != metrics.key())
    {
      let mut panel = LayeredBitmap::new(size, size)?;
      panel
        .pixels_mut()
        .copy_from_slice(panel_pixels(metrics)?.as_ref());
      self.panel = Some((metrics.key(), panel));
    }
    let Some((_, panel)) = &self.panel else {
      return Err("Magnifier panel unavailable".into());
    };
    let blend = BLENDFUNCTION {
      BlendOp: AC_SRC_OVER as u8,
      BlendFlags: 0,
      SourceConstantAlpha: lens.alpha,
      AlphaFormat: AC_SRC_ALPHA as u8,
    };
    // SAFETY: both DCs are live on this overlay thread; the source is the whole panel bitmap.
    let blended = unsafe {
      AlphaBlend(
        dc,
        lens.rect.left,
        lens.rect.top,
        size,
        size,
        panel.dc,
        0,
        0,
        size,
        size,
        blend,
      )
    };
    if !blended.as_bool() {
      return Err("Magnifier panel blending failed".into());
    }
    Ok(())
  }
}

/// Pixels computed once per process and shared by every overlay thread, keyed by what they
/// depend on. A desktop has a few display scalings, so the list stays short.
struct Cache<K> {
  entries: Mutex<Vec<(K, Arc<[u8]>)>>,
}

impl<K: PartialEq + Copy> Cache<K> {
  const fn new() -> Self {
    Self {
      entries: Mutex::new(Vec::new()),
    }
  }

  fn find(&self, key: K) -> Option<Arc<[u8]>> {
    let entries = self.entries.lock().ok()?;
    entries
      .iter()
      .find(|(found, _)| *found == key)
      .map(|(_, pixels)| Arc::clone(pixels))
  }

  /// Renders outside the lock, so a slow render never holds up a lookup for another key.
  fn get_or_try_insert<E>(
    &self,
    key: K,
    render: impl FnOnce() -> Result<Vec<u8>, E>,
  ) -> Result<Arc<[u8]>, E> {
    if let Some(pixels) = self.find(key) {
      return Ok(pixels);
    }
    let pixels: Arc<[u8]> = render()?.into();
    match self.entries.lock() {
      Ok(mut entries) => match entries.iter().find(|(found, _)| *found == key) {
        Some((_, existing)) => Ok(Arc::clone(existing)),
        None => {
          entries.push((key, Arc::clone(&pixels)));
          Ok(pixels)
        },
      },
      // A poisoned cache still serves this render; the next lookup renders again.
      Err(_) => Ok(pixels),
    }
  }
}

/// The plain lens's panel as premultiplied BGRA, rendered once per display scaling by Direct2D
/// chrome. Its palette never changes, and plain bytes can be shared by every overlay thread.
static PANELS: Cache<u32> = Cache::new();

fn panel_pixels(metrics: &Metrics) -> Result<Arc<[u8]>, String> {
  PANELS.get_or_try_insert(metrics.key(), || render_panel(metrics))
}

/// Chrome composites onto a transparent surface unchanged, so these are its own pixels.
fn render_panel(metrics: &Metrics) -> Result<Vec<u8>, String> {
  let size = metrics.lens();
  let mut surface = LayeredBitmap::new(size, size)?;
  let rect = RECT {
    left: 0,
    top: 0,
    right: size,
    bottom: size,
  };
  let mut scene = Scene::scaled(metrics.scale).map_err(|error| error.to_rich_string())?;
  scene.panel(rect).map_err(|error| error.to_rich_string())?;
  Renderer::default()
    .render_with_opacity(surface.dc, rect, &scene, u8::MAX)
    .map_err(|error| error.to_rich_string())?;
  Ok(surface.pixels_mut().to_vec())
}

/// Grid and corner layers per display scaling and zoom, computed once per process.
static OVERLAYS: Cache<(u32, i32)> = Cache::new();

fn cached_overlay_pixels(zoom: i32, metrics: &Metrics) -> Arc<[u8]> {
  let rendered: Result<_, std::convert::Infallible> =
    OVERLAYS.get_or_try_insert((metrics.key(), zoom), || Ok(overlay_pixels(zoom, metrics)));
  match rendered {
    Ok(pixels) => pixels,
    Err(never) => match never {},
  }
}

/// Renders each monitor's lens panel and default zoom layer at launch, off the overlay path, so
/// even the first selection after launch skips that work. Idempotent; a failure is logged and the
/// first lens renders them itself.
pub fn warm_up() {
  static STARTED: std::sync::Once = std::sync::Once::new();
  STARTED.call_once(|| {
    let spawned = std::thread::Builder::new()
      .name("flinch-magnifier-warmup".into())
      .spawn(|| {
        let mut scales: Vec<f32> = crate::monitors::list_monitors()
          .iter()
          .map(|monitor| Metrics::new(monitor.dpi_scale as f32).scale)
          .collect();
        scales.sort_by(f32::total_cmp);
        scales.dedup();
        if scales.is_empty() {
          scales.push(1.0);
        }
        for scale in scales {
          let metrics = Metrics::new(scale);
          if let Err(error) = panel_pixels(&metrics) {
            tracing::warn!(%error, scale, "Magnifier panel warm-up failed; the first lens renders it");
          }
          drop(cached_overlay_pixels(
            metrics.zooms[DEFAULT_ZOOM_LEVEL],
            &metrics,
          ));
        }
      });
    if let Err(error) = spawned {
      tracing::warn!(%error, "Magnifier warm-up thread failed to start");
    }
  });
}

impl Layers {
  fn new(zoom: i32, metrics: &Metrics) -> Result<Self, String> {
    let size = metrics.image as u32;
    Ok(Self {
      image: ScreenshotBitmap::from_rgba(&vec![0u8; (size * size * 4) as usize], size, size)?,
      overlay: ScreenshotBitmap::from_rgba(&cached_overlay_pixels(zoom, metrics), size, size)?,
      zoom,
      size: metrics.image,
    })
  }
}

/// The frozen capture's pixel, read from the overlay's own screenshot bitmap.
fn pixel_color(shot_dc: HDC, focus: (i32, i32)) -> Result<[u8; 3], String> {
  // SAFETY: the shot DC is a live memory DC owned by this overlay thread.
  let color = unsafe { windows::Win32::Graphics::Gdi::GetPixel(shot_dc, focus.0, focus.1) };
  if color.0 == u32::MAX {
    return Err("Cannot read the magnified pixel".into());
  }
  Ok([
    (color.0 & 0xFF) as u8,
    ((color.0 >> 8) & 0xFF) as u8,
    ((color.0 >> 16) & 0xFF) as u8,
  ])
}

/// The swatch and its HEX, centered together under the image and midway between it and the
/// panel's bottom edge. The swatch's outline is a ring painted under it, so the two never
/// disagree at the corners. `label_width` is measured at the scene's scaling.
fn swatch_row(
  scene: &mut Scene,
  lens: RECT,
  color: [u8; 3],
  label: &str,
  label_width: f32,
  metrics: &Metrics,
) -> anyhow::Result<()> {
  let image_bottom = lens.top + metrics.inset + metrics.image;
  let middle = image_bottom + (lens.bottom - image_bottom) / 2;
  let label_width = label_width.ceil() as i32;
  let swatch = metrics.swatch_size;
  let group = swatch + metrics.swatch_gap + label_width;
  let left = lens.left + (lens.right - lens.left - group) / 2;
  let ring = RECT {
    left,
    top: middle - swatch / 2,
    right: left + swatch,
    bottom: middle - swatch / 2 + swatch,
  };
  scene.rounded(ring, 3.5 * metrics.scale, theme::OUTLINE, u8::MAX)?;
  let line = metrics.line;
  let fill = RECT {
    left: ring.left + line,
    top: ring.top + line,
    right: ring.right - line,
    bottom: ring.bottom - line,
  };
  scene.rounded(
    fill,
    (3.5 * metrics.scale - line as f32).max(0.0),
    color,
    u8::MAX,
  )?;
  let text = RECT {
    left: ring.right + metrics.swatch_gap,
    top: middle - metrics.swatch_row / 2,
    right: ring.right + metrics.swatch_gap + label_width + 2 * line,
    bottom: middle + metrics.swatch_row / 2,
  };
  scene.styled_text(text, label, SWATCH_LABEL, theme::TEXT)
}

/// How much of this pixel the rounded image covers, antialiased at its corners.
fn image_coverage(x: i32, y: i32, metrics: &Metrics) -> f32 {
  let radius = metrics.radius;
  let edge = |value: i32| {
    let center = value as f32 + 0.5;
    let far = metrics.image as f32 - radius;
    if center < radius {
      radius - center
    } else if center > far {
      center - far
    } else {
      0.0
    }
  };
  let (dx, dy) = (edge(x), edge(y));
  if dx == 0.0 || dy == 0.0 {
    return 1.0;
  }
  (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0)
}

/// Premultiplied layer over the image: the grid, then panel color outside the rounded corners.
/// Painting the panel's own color there matches a true cutout, because the image sits on it.
fn overlay_pixels(zoom: i32, metrics: &Metrics) -> Vec<u8> {
  let size = metrics.image as usize;
  let grid = metrics.grid(zoom);
  let line = metrics.line;
  let center = center_cell(zoom, metrics.image);
  let on_grid = |value: i32| grid && (value - center).rem_euclid(zoom) < line;
  let mut pixels = vec![0u8; size * size * 4];
  for (index, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
    let (x, y) = ((index % size) as i32, (index / size) as i32);
    let grid = if on_grid(x) || on_grid(y) {
      f32::from(GRID_ALPHA) / 255.0
    } else {
      0.0
    };
    let panel = 1.0 - image_coverage(x, y, metrics);
    for (channel, color) in pixel.iter_mut().zip(theme::SURFACE) {
      *channel = (f32::from(color) * panel).round() as u8;
    }
    pixel[3] = ((1.0 - (1.0 - grid) * (1.0 - panel)) * 255.0).round() as u8;
  }
  pixels
}

fn contains(outer: RECT, inner: RECT) -> bool {
  outer.left <= inner.left
    && outer.top <= inner.top
    && outer.right >= inner.right
    && outer.bottom >= inner.bottom
}

/// # Safety
/// `dc` and `shot_dc` must be live memory DCs owned by the calling overlay thread.
unsafe fn fill(dc: HDC, rect: RECT, color: COLORREF) -> Result<(), String> {
  // SAFETY: the brush is created, used and deleted on this thread.
  let brush = unsafe { CreateSolidBrush(color) };
  if brush.is_invalid() {
    return Err("Magnifier brush creation failed".into());
  }
  // SAFETY: the caller owns dc and the brush is live until the delete below.
  let filled = unsafe { FillRect(dc, &rect, brush) };
  // SAFETY: the brush is not selected into any DC.
  let _ = unsafe { DeleteObject(brush.into()) };
  if filled == 0 {
    return Err("Magnifier fill failed".into());
  }
  Ok(())
}

/// A box around the marked pixel and ticks pointing at it, each `line` wide, in red with a dark
/// outline outside the box and around the ticks.
///
/// # Safety
/// `dc` must be a live memory DC owned by the calling overlay thread.
unsafe fn crosshair(dc: HDC, image: RECT, zoom: i32, metrics: &Metrics) -> Result<(), String> {
  let line = metrics.line;
  let pixel_left = image.left + center_cell(zoom, metrics.image);
  let pixel_top = image.top + center_cell(zoom, metrics.image);
  let center_x = pixel_left + (zoom - line) / 2;
  let center_y = pixel_top + (zoom - line) / 2;
  let box_rect = |inset: i32| RECT {
    left: pixel_left - inset,
    top: pixel_top - inset,
    right: pixel_left + zoom + inset,
    bottom: pixel_top + zoom + inset,
  };
  let frame = |rect: RECT| {
    [
      RECT {
        bottom: rect.top + line,
        ..rect
      },
      RECT {
        top: rect.bottom - line,
        ..rect
      },
      RECT {
        right: rect.left + line,
        ..rect
      },
      RECT {
        left: rect.right - line,
        ..rect
      },
    ]
  };
  let reach = 2 * line;
  let tick = metrics.tick;
  let ticks = |grow: i32| {
    [
      RECT {
        left: center_x - grow,
        right: center_x + line + grow,
        top: pixel_top - reach - tick,
        bottom: pixel_top - reach,
      },
      RECT {
        left: center_x - grow,
        right: center_x + line + grow,
        top: pixel_top + zoom + reach,
        bottom: pixel_top + zoom + reach + tick,
      },
      RECT {
        left: pixel_left - reach - tick,
        right: pixel_left - reach,
        top: center_y - grow,
        bottom: center_y + line + grow,
      },
      RECT {
        left: pixel_left + zoom + reach,
        right: pixel_left + zoom + reach + tick,
        top: center_y - grow,
        bottom: center_y + line + grow,
      },
    ]
  };
  // A dark outline keeps the marks readable over any capture content, red included.
  for rect in frame(box_rect(2 * line)).into_iter().chain(ticks(line)) {
    // SAFETY: forwarded from this function's contract.
    unsafe { fill(dc, rect, CROSSHAIR_OUTLINE) }?;
  }
  for rect in frame(box_rect(line)).into_iter().chain(ticks(0)) {
    // SAFETY: forwarded from this function's contract.
    unsafe { fill(dc, rect, CROSSHAIR_COLOR) }?;
  }
  Ok(())
}

/// Builds the magnified image in its own layer so the whole lens can fade as one.
///
/// # Safety
/// `shot_dc` and the layer DCs must be live memory DCs owned by the calling overlay thread.
unsafe fn compose(
  layers: &Layers,
  shot_dc: HDC,
  capture_width: i32,
  capture_height: i32,
  focus: (i32, i32),
  metrics: &Metrics,
) -> Result<(), String> {
  let dc = layers.image.dc;
  let zoom = layers.zoom;
  let size = metrics.image;
  let image = RECT {
    left: 0,
    top: 0,
    right: size,
    bottom: size,
  };
  // SAFETY: forwarded from this function's contract.
  unsafe { fill(dc, image, OUTSIDE_COLOR) }?;
  if let Some(clip) = source_clip(focus, capture_width, capture_height, zoom, size) {
    let width = clip.source.right - clip.source.left;
    let height = clip.source.bottom - clip.source.top;
    // SAFETY: dc is live; the previous mode is restored below on every path.
    let previous = unsafe { SetStretchBltMode(dc, COLORONCOLOR) };
    // SAFETY: both DCs are live and the source rectangle lies inside the capture.
    let result = unsafe {
      StretchBlt(
        dc,
        clip.image_x,
        clip.image_y,
        width * zoom,
        height * zoom,
        Some(shot_dc),
        clip.source.left,
        clip.source.top,
        width,
        height,
        SRCCOPY,
      )
    };
    // SAFETY: restores the mode saved above on the same DC.
    unsafe { SetStretchBltMode(dc, STRETCH_BLT_MODE(previous)) };
    if !result.as_bool() {
      return Err("Magnifier sampling failed".into());
    }
  }
  let blend = BLENDFUNCTION {
    BlendOp: AC_SRC_OVER as u8,
    BlendFlags: 0,
    SourceConstantAlpha: u8::MAX,
    AlphaFormat: AC_SRC_ALPHA as u8,
  };
  // SAFETY: both layers are live and share the image size.
  let gridded = unsafe {
    AlphaBlend(
      dc,
      0,
      0,
      size,
      size,
      layers.overlay.dc,
      0,
      0,
      size,
      size,
      blend,
    )
  };
  if !gridded.as_bool() {
    return Err("Magnifier overlay failed".into());
  }
  // SAFETY: forwarded from this function's contract.
  unsafe { crosshair(dc, image, zoom, metrics) }
}

#[cfg(test)]
mod tests {
  use super::super::tests::*;
  use super::*;
  use windows::Win32::Graphics::Gdi::GetPixel;

  #[test]
  fn paint_failure_stops_the_lens_without_losing_the_area_to_clear() {
    let now = Instant::now();
    let mut magnifier = Magnifier::new(true);
    let drawn = drawing((300.0, 300.0));
    let [_, painted] = step(&mut magnifier, &drawn, now, true);
    magnifier.turn_off();
    assert!(magnifier.lens().is_none());
    assert_eq!(step(&mut magnifier, &drawn, now, true)[0], painted);
    assert!(
      !magnifier.animating(),
      "a failed lens never keeps the clock running"
    );
    assert!(!magnifier.needs_update());
  }

  fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    COLORREF(u32::from(red) | (u32::from(green) << 8) | (u32::from(blue) << 16))
  }

  const FULL: RECT = RECT {
    left: 0,
    top: 0,
    right: 200,
    bottom: 200,
  };

  fn painted(focus: (i32, i32), rgba: &[u8], alpha: u8, damage: RECT) -> (ScreenshotBitmap, RECT) {
    let shot = ScreenshotBitmap::from_rgba(rgba, 64, 64).expect("synthetic capture");
    let target =
      ScreenshotBitmap::from_rgba(&vec![0u8; 200 * 200 * 4], 200, 200).expect("synthetic target");
    let rect = RECT {
      left: 10,
      top: 10,
      right: 10 + LENS_SIZE,
      bottom: 10 + LENS_SIZE,
    };
    let mut magnifier = Magnifier::new(true);
    magnifier.lens = Some(Lens {
      focus,
      rect,
      alpha,
      zoom: ZOOM,
      scale: 1.0,
    });
    magnifier
      .paint(target.dc, shot.dc, 64, 64, damage)
      .expect("lens paints");
    (target, rect)
  }

  /// The shared panel must look exactly like the Direct2D chrome it replaced, at any opacity
  /// and over any scene, and a plain lens must never set up Direct2D (that setup
  /// cost about 1.9 ms on every overlay's first frame).
  #[test]
  fn the_shared_panel_matches_direct2d_chrome_and_skips_its_setup() {
    let size = 200u32;
    let scene_pixels: Vec<u8> = (0..size * size)
      .flat_map(|i| [(i % 251) as u8, (i % 197) as u8, (i % 83) as u8, 255])
      .collect();
    let rect = RECT {
      left: 17,
      top: 23,
      right: 17 + LENS_SIZE,
      bottom: 23 + LENS_SIZE,
    };
    for alpha in [u8::MAX, 140, 9] {
      let cached = ScreenshotBitmap::from_rgba(&scene_pixels, size, size).expect("scene");
      let mut magnifier = Magnifier::new(true);
      magnifier
        .paint_panel(
          cached.dc,
          Lens {
            focus: (0, 0),
            rect,
            alpha,
            zoom: ZOOM,
            scale: 1.0,
          },
          &Metrics::new(1.0),
        )
        .expect("shared panel");
      assert_eq!(magnifier.chrome.surface_misses, 0, "no Direct2D surface");
      let direct = ScreenshotBitmap::from_rgba(&scene_pixels, size, size).expect("scene");
      let mut scene = Scene::default();
      scene.panel(rect).expect("panel");
      Renderer::default()
        .render_with_opacity(direct.dc, rect, &scene, alpha)
        .expect("Direct2D panel");
      let mut cached = cached;
      let mut direct = direct;
      assert!(
        cached.to_rgba().expect("cached pixels") == direct.to_rgba().expect("direct pixels"),
        "alpha {alpha}"
      );
    }
    // The plain lens paints fully without chrome; the Color Picker still uses it for its HEX.
    let shot = ScreenshotBitmap::from_rgba(&vec![120u8; 64 * 64 * 4], 64, 64).expect("capture");
    let target = ScreenshotBitmap::from_rgba(&vec![0u8; 200 * 200 * 4], 200, 200).expect("target");
    let mut plain = Magnifier::new(true);
    plain.lens = Some(Lens {
      focus: (10, 10),
      rect: RECT {
        left: 10,
        top: 10,
        right: 10 + LENS_SIZE,
        bottom: 10 + LENS_SIZE,
      },
      alpha: u8::MAX,
      zoom: ZOOM,
      scale: 1.0,
    });
    plain
      .paint(target.dc, shot.dc, 64, 64, FULL)
      .expect("plain lens");
    assert_eq!(plain.chrome.surface_misses, 0);
    let mut picker = Magnifier::picker();
    picker.lens = Some(Lens {
      focus: (10, 10),
      rect: RECT {
        left: 10,
        top: 10,
        right: 10 + LENS_SIZE,
        bottom: 10 + LENS_SIZE + SWATCH_ROW,
      },
      alpha: u8::MAX,
      zoom: ZOOM,
      scale: 1.0,
    });
    picker
      .paint(target.dc, shot.dc, 64, 64, FULL)
      .expect("picker lens");
    assert_eq!(picker.chrome.surface_misses, 1);
  }

  #[test]
  fn cached_layers_equal_freshly_computed_ones_at_every_zoom_and_scaling() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
      let metrics = Metrics::new(scale);
      for zoom in metrics.zooms {
        for pass in ["fresh", "cached"] {
          assert_eq!(
            cached_overlay_pixels(zoom, &metrics).as_ref(),
            overlay_pixels(zoom, &metrics).as_slice(),
            "{scale} zoom {zoom} {pass}"
          );
        }
      }
    }
  }

  #[test]
  fn a_scaled_lens_paints_its_marked_pixel_centered_with_thicker_marks() {
    let metrics = Metrics::new(2.0);
    let size = metrics.lens();
    let mut rgba = vec![255u8; 64 * 64 * 4];
    let marked = (30 * 64 + 30) * 4;
    rgba[marked..marked + 3].copy_from_slice(&[10, 200, 40]);
    let shot = ScreenshotBitmap::from_rgba(&rgba, 64, 64).expect("capture");
    let canvas = (size + 40) as u32;
    let target =
      ScreenshotBitmap::from_rgba(&vec![0u8; (canvas * canvas * 4) as usize], canvas, canvas)
        .expect("target");
    let rect = RECT {
      left: 10,
      top: 10,
      right: 10 + size,
      bottom: 10 + size,
    };
    let zoom = metrics.zooms[1];
    let mut magnifier = Magnifier::new(true);
    magnifier.lens = Some(Lens {
      focus: (30, 30),
      rect,
      alpha: u8::MAX,
      zoom,
      scale: 2.0,
    });
    let full = RECT {
      left: 0,
      top: 0,
      right: canvas as i32,
      bottom: canvas as i32,
    };
    magnifier
      .paint(target.dc, shot.dc, 64, 64, full)
      .expect("scaled lens paints");
    let cell = rect.left + metrics.inset + center_cell(zoom, metrics.image);
    // SAFETY: the target DC is live and these points lie inside it.
    let at = |x: i32, y: i32| unsafe { GetPixel(target.dc, x, y) };
    assert_eq!(at(cell + zoom / 2, cell + zoom / 2), rgb(10, 200, 40));
    assert_eq!(
      at(cell + 2, cell + 2),
      rgb(10, 200, 40),
      "past the two-pixel grid line"
    );
    // Two-pixel red box, then a two-pixel outline, outside the marked pixel.
    for offset in [1, 2] {
      assert_eq!(
        at(cell - offset, cell + zoom / 2),
        CROSSHAIR_COLOR,
        "{offset}"
      );
    }
    for offset in [3, 4] {
      assert_eq!(
        at(cell - offset, cell + zoom / 2),
        CROSSHAIR_OUTLINE,
        "{offset}"
      );
    }
    // The scaled panel is the Direct2D chrome panel at 200%.
    let mut cached =
      ScreenshotBitmap::from_rgba(&vec![40u8; (canvas * canvas * 4) as usize], canvas, canvas)
        .expect("scene");
    let mut fresh = Magnifier::new(true);
    fresh
      .paint_panel(
        cached.dc,
        Lens {
          focus: (0, 0),
          rect,
          alpha: 200,
          zoom,
          scale: 2.0,
        },
        &metrics,
      )
      .expect("panel");
    let mut direct =
      ScreenshotBitmap::from_rgba(&vec![40u8; (canvas * canvas * 4) as usize], canvas, canvas)
        .expect("scene");
    let mut scene = Scene::scaled(2.0).expect("scene");
    scene.panel(rect).expect("panel");
    Renderer::default()
      .render_with_opacity(direct.dc, rect, &scene, 200)
      .expect("Direct2D panel");
    assert!(cached.to_rgba().expect("cached") == direct.to_rgba().expect("direct"));
  }

  /// The Color Picker lens's first paint on a fresh overlay thread, without and with the spare
  /// chrome renderer the app keeps ready. Offscreen.
  #[test]
  #[ignore = "timing probe; run explicitly"]
  fn picker_first_paint_cost_probe() {
    let first_paint = || {
      std::thread::spawn(|| {
        let shot = ScreenshotBitmap::from_rgba(&vec![90u8; 64 * 64 * 4], 64, 64).expect("capture");
        let target =
          ScreenshotBitmap::from_rgba(&vec![0u8; 300 * 300 * 4], 300, 300).expect("target");
        let mut picker = Magnifier::picker();
        picker.lens = Some(Lens {
          focus: (10, 10),
          rect: RECT {
            left: 10,
            top: 10,
            right: 10 + LENS_SIZE,
            bottom: 10 + LENS_SIZE + SWATCH_ROW,
          },
          alpha: u8::MAX,
          zoom: ZOOM,
          scale: 1.0,
        });
        let full = RECT {
          left: 0,
          top: 0,
          right: 300,
          bottom: 300,
        };
        let started = Instant::now();
        picker
          .paint(target.dc, shot.dc, 64, 64, full)
          .expect("picker");
        started.elapsed().as_secs_f64() * 1000.0
      })
      .join()
      .expect("overlay thread")
    };
    let cold: Vec<f64> = (0..4).map(|_| first_paint()).collect();
    crate::overlay::chrome::warm_up();
    let warm: Vec<f64> = (0..4)
      .map(|_| {
        // Give the replacement spare time to build between overlays, as real use does.
        std::thread::sleep(Duration::from_millis(100));
        first_paint()
      })
      .collect();
    eprintln!("picker first paint without spare: {cold:.3?} ms; with spare: {warm:.3?} ms");
  }

  /// Where a fresh lens's first paint spends its time over a 1440p capture. Offscreen.
  #[test]
  #[ignore = "timing probe; run explicitly"]
  fn first_paint_cost_probe() {
    let (width, height) = (2560u32, 1440u32);
    let shot =
      ScreenshotBitmap::from_rgba(&vec![90u8; (width * height * 4) as usize], width, height)
        .expect("capture");
    let target =
      ScreenshotBitmap::from_rgba(&vec![0u8; (width * height * 4) as usize], width, height)
        .expect("target");
    let rect = RECT {
      left: 600,
      top: 400,
      right: 600 + LENS_SIZE,
      bottom: 400 + LENS_SIZE,
    };
    let damage = RECT {
      left: 0,
      top: 0,
      right: width as i32,
      bottom: height as i32,
    };
    let lens = Lens {
      focus: (580, 380),
      rect,
      alpha: u8::MAX,
      zoom: ZOOM,
      scale: 1.0,
    };
    for round in 0..5 {
      let mut magnifier = Magnifier::new(true);
      magnifier.lens = Some(lens);
      let started = Instant::now();
      magnifier
        .paint(target.dc, shot.dc, width as i32, height as i32, damage)
        .expect("first paint");
      let first = started.elapsed();
      let started = Instant::now();
      magnifier
        .paint(target.dc, shot.dc, width as i32, height as i32, damage)
        .expect("second paint");
      let second = started.elapsed();
      let started = Instant::now();
      let mut renderer = Renderer::default();
      let mut scene = Scene::default();
      scene.panel(rect).expect("panel");
      renderer
        .render_with_opacity(target.dc, rect, &scene, u8::MAX)
        .expect("chrome");
      let chrome = started.elapsed();
      let started = Instant::now();
      let _ = Layers::new(ZOOM, &Metrics::new(1.0)).expect("layers");
      let layers = started.elapsed();
      eprintln!(
        "round {round}: first {:.3} ms, second {:.3} ms, fresh chrome panel {:.3} ms, layers {:.3} ms",
        first.as_secs_f64() * 1000.0,
        second.as_secs_f64() * 1000.0,
        chrome.as_secs_f64() * 1000.0,
        layers.as_secs_f64() * 1000.0
      );
    }
  }

  #[test]
  fn sampling_is_sharp_gridded_and_leaves_the_desktop_edge_empty() {
    let (width, height) = (64usize, 64usize);
    let mut rgba = vec![255u8; width * height * 4];
    for y in 0..height {
      for x in 0..width {
        let pixel = (y * width + x) * 4;
        let on = (x + y).is_multiple_of(2);
        rgba[pixel] = if on { 200 } else { 10 };
        rgba[pixel + 1] = 40;
        rgba[pixel + 2] = if on { 10 } else { 200 };
      }
    }
    let (target, rect) = painted((0, 30), &rgba, u8::MAX, FULL);
    let image = (rect.left + PANEL_INSET, rect.top + PANEL_INSET);
    // SAFETY: the target DC is live and these points lie inside it.
    let at = |x: i32, y: i32| unsafe { GetPixel(target.dc, x, y) };

    assert_eq!(
      at(rect.left + 2, rect.top + 40),
      OUTSIDE_COLOR,
      "panel surface"
    );
    assert_eq!(
      at(image.0 + 2, image.1 + 2),
      OUTSIDE_COLOR,
      "left of the desktop stays empty"
    );
    // Source column 2, row 18 sits away from the crosshair at lens cell (14, 0).
    let cell = |column: i32, dx: i32| at(image.0 + column * ZOOM + dx, image.1 + 2);
    let expected = |x: usize, y: usize| {
      if (x + y).is_multiple_of(2) {
        rgb(200, 40, 10)
      } else {
        rgb(10, 40, 200)
      }
    };
    assert_eq!(cell(14, 1), expected(2, 18));
    assert_eq!(
      cell(14, ZOOM - 1),
      expected(2, 18),
      "one source pixel is one flat block"
    );
    assert_eq!(cell(15, 1), expected(3, 18), "neighbours are not blended");
    assert_ne!(
      cell(14, 0),
      cell(14, 1),
      "the grid marks the pixel boundary"
    );
  }

  #[test]
  fn crosshair_is_flinch_red_and_leaves_the_marked_pixel_visible() {
    let (target, rect) = painted((30, 30), &vec![255u8; 64 * 64 * 4], u8::MAX, FULL);
    let corner = PANEL_INSET + (SOURCE_PIXELS / 2) * ZOOM;
    // SAFETY: the target DC is live and these points lie inside it.
    let at = |x: i32, y: i32| unsafe { GetPixel(target.dc, rect.left + x, rect.top + y) };
    assert_eq!(at(corner - 1, corner - 1), CROSSHAIR_COLOR);
    assert_eq!(at(corner - 2, corner - 2), CROSSHAIR_OUTLINE);
    assert_eq!(at(corner + 2, corner + 2), rgb(255, 255, 255));
  }

  #[test]
  fn image_corners_are_rounded_into_the_panel() {
    let (target, rect) = painted((30, 30), &vec![255u8; 64 * 64 * 4], u8::MAX, FULL);
    let image = (rect.left + PANEL_INSET, rect.top + PANEL_INSET);
    // SAFETY: the target DC is live and these points lie inside it.
    let at = |x: i32, y: i32| unsafe { GetPixel(target.dc, x, y) };
    let far = IMAGE_SIZE - 1;
    for (x, y) in [(0, 0), (far, 0), (0, far), (far, far)] {
      assert_eq!(
        at(image.0 + x, image.1 + y),
        OUTSIDE_COLOR,
        "corner {x},{y}"
      );
    }
    assert_eq!(
      at(image.0 + 11, image.1 + 2),
      rgb(255, 255, 255),
      "past the curve"
    );
    let edge = image_coverage(3, 2, &Metrics::new(1.0));
    assert!(
      edge > 0.0 && edge < 1.0,
      "the curve is antialiased, was {edge}"
    );
  }

  #[test]
  fn grid_follows_the_zoom_and_steps_aside_when_pixels_are_tiny() {
    let line = |zoom: i32, x: usize, y: usize| {
      overlay_pixels(zoom, &Metrics::new(1.0))[(y * IMAGE_SIZE as usize + x) * 4 + 3]
    };
    let center = center_cell(9, IMAGE_SIZE) as usize;
    assert_eq!(line(9, center, 62), GRID_ALPHA);
    assert_eq!(line(9, center + 9, 62), GRID_ALPHA);
    assert_eq!(line(9, center + 4, 60), 0);
    assert_eq!(line(3, center, 62), 0);
  }

  #[test]
  fn higher_zoom_shows_the_same_pixel_larger() {
    let mut rgba = vec![255u8; 64 * 64 * 4];
    let marked = (30 * 64 + 30) * 4;
    rgba[marked..marked + 3].copy_from_slice(&[10, 200, 40]);
    let shot = ScreenshotBitmap::from_rgba(&rgba, 64, 64).expect("synthetic capture");
    let target =
      ScreenshotBitmap::from_rgba(&vec![0u8; 200 * 200 * 4], 200, 200).expect("synthetic target");
    let rect = RECT {
      left: 10,
      top: 10,
      right: 10 + LENS_SIZE,
      bottom: 10 + LENS_SIZE,
    };
    let mut magnifier = Magnifier::new(true);
    magnifier.lens = Some(Lens {
      focus: (30, 30),
      rect,
      alpha: u8::MAX,
      zoom: 17,
      scale: 1.0,
    });
    magnifier
      .paint(target.dc, shot.dc, 64, 64, FULL)
      .expect("lens paints");
    let cell = center_cell(17, IMAGE_SIZE) + PANEL_INSET;
    // SAFETY: the target DC is live and these points lie inside it.
    let at = |x: i32, y: i32| unsafe { GetPixel(target.dc, rect.left + x, rect.top + y) };
    assert_eq!(at(cell + 8, cell + 8), rgb(10, 200, 40));
    assert_eq!(at(cell + 15, cell + 15), rgb(10, 200, 40));
    assert_eq!(at(cell + 20, cell + 20), rgb(255, 255, 255));
  }

  #[test]
  fn the_picker_lens_is_taller_flips_at_the_bottom_and_shows_the_marked_pixel_swatch() {
    let now = Instant::now();
    let mut picker = Magnifier::picker();
    step(&mut picker, &hover((600.0, 400.0)), now, false);
    let lens = picker.lens().expect("always on");
    assert_eq!(lens.rect.right - lens.rect.left, LENS_SIZE);
    assert_eq!(lens.rect.bottom - lens.rect.top, LENS_SIZE + SWATCH_ROW);
    // Near the bottom the taller lens flips above the pointer where a square one would fit.
    let near = (1080 - POINTER_GAP - LENS_SIZE - SWATCH_ROW / 2) as f64;
    step(&mut picker, &hover((600.0, near)), now, false);
    assert!(picker.lens().expect("on").rect.bottom <= near as i32);

    let mut rgba = vec![0u8; 64 * 64 * 4];
    let at = (20 * 64 + 30) * 4;
    rgba[at..at + 4].copy_from_slice(&[217, 47, 47, 255]);
    let shot = ScreenshotBitmap::from_rgba(&rgba, 64, 64).expect("synthetic capture");
    let target =
      ScreenshotBitmap::from_rgba(&vec![0u8; 200 * 200 * 4], 200, 200).expect("synthetic target");
    let rect = RECT {
      left: 10,
      top: 10,
      right: 10 + LENS_SIZE,
      bottom: 10 + LENS_SIZE + SWATCH_ROW,
    };
    let mut picker = Magnifier::picker();
    picker.lens = Some(Lens {
      focus: (30, 20),
      rect,
      alpha: u8::MAX,
      zoom: ZOOM,
      scale: 1.0,
    });
    picker
      .paint(target.dc, shot.dc, 64, 64, FULL)
      .expect("picker lens paints");
    let image_bottom = rect.top + PANEL_INSET + IMAGE_SIZE;
    let middle = image_bottom + (rect.bottom - image_bottom) / 2;
    // SAFETY: the target DC is live and every point read lies inside it.
    let at = |x: i32, y: i32| unsafe { GetPixel(target.dc, x, y) };
    let marked = rgb(217, 47, 47);
    let swatch: Vec<i32> = (rect.left..rect.right)
      .filter(|x| at(*x, middle) == marked)
      .collect();
    assert_eq!(swatch.len() as i32, SWATCH_SIZE - 2, "the swatch's fill");
    let outline = rgb(theme::OUTLINE[0], theme::OUTLINE[1], theme::OUTLINE[2]);
    assert_eq!(
      at(swatch[0] - 1, middle),
      outline,
      "a ring, not a stroke over the fill"
    );
    let surface = rgb(theme::SURFACE[0], theme::SURFACE[1], theme::SURFACE[2]);
    // Inside the panel outline, which also differs from the surface.
    let text: Vec<i32> = (swatch[swatch.len() - 1] + 2..rect.right - PANEL_INSET)
      .filter(|x| (middle - 6..middle + 6).any(|y| at(*x, y) != surface))
      .collect();
    let (first, last) = (text[0], text[text.len() - 1]);
    assert!(
      first - (swatch[swatch.len() - 1] + 1) <= SWATCH_GAP + 2,
      "the HEX sits right beside the swatch"
    );
    let (left_margin, right_margin) = (swatch[0] - 1 - rect.left, rect.right - 1 - last);
    assert!(text.len() > 10, "the HEX is drawn");
    assert!(
      (left_margin - right_margin).abs() <= 4,
      "centered: {left_margin} vs {right_margin}"
    );
    assert_eq!(hex([217, 47, 47]), "#D92F2F");
  }

  #[test]
  #[ignore = "explicit offscreen Color Picker lens preview"]
  fn render_picker_lens_preview() {
    let output = std::path::PathBuf::from(
      std::env::var("FLINCH_MAGNIFIER_PREVIEW_OUTPUT").expect("output directory"),
    );
    std::fs::create_dir_all(&output).expect("output");
    for (name, color) in [
      ("red", [217u8, 47, 47]),
      ("black", [0, 0, 0]),
      ("white", [255, 255, 255]),
    ] {
      let mut rgba = vec![0u8; 64 * 64 * 4];
      for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let shade = ((index % 64 + index / 64) * 3) as u8;
        pixel.copy_from_slice(&[shade, 90, 160 - shade / 2, 255]);
      }
      let at = (20 * 64 + 30) * 4;
      rgba[at..at + 4].copy_from_slice(&[color[0], color[1], color[2], 255]);
      let shot = ScreenshotBitmap::from_rgba(&rgba, 64, 64).expect("synthetic capture");
      let mut target =
        ScreenshotBitmap::from_rgba(&vec![255u8; 200 * 200 * 4], 200, 200).expect("target");
      let mut picker = Magnifier::picker();
      picker.lens = Some(Lens {
        focus: (30, 20),
        rect: RECT {
          left: 20,
          top: 20,
          right: 20 + LENS_SIZE,
          bottom: 20 + LENS_SIZE + SWATCH_ROW,
        },
        alpha: u8::MAX,
        zoom: 9,
        scale: 1.0,
      });
      picker
        .paint(target.dc, shot.dc, 64, 64, FULL)
        .expect("lens paints");
      let pixels = target.to_rgba().expect("pixels");
      image::RgbaImage::from_raw(200, 200, pixels)
        .expect("image")
        .save(output.join(format!("picker-{name}.png")))
        .expect("save");
    }
  }

  #[test]
  fn fading_lens_blends_with_the_scene() {
    let (target, rect) = painted((30, 30), &vec![255u8; 64 * 64 * 4], 128, FULL);
    let x = rect.left + PANEL_INSET + 2 * ZOOM + 2;
    let y = rect.top + PANEL_INSET + 2 * ZOOM + 2;
    // SAFETY: the target DC is live and this point lies inside it.
    let red = unsafe { GetPixel(target.dc, x, y) }.0 & 0xFF;
    assert!(
      (100..=156).contains(&red),
      "half-faded white over black was {red}"
    );
  }

  #[test]
  fn translucent_frame_waits_for_damage_that_covers_it() {
    let partial = RECT {
      left: 0,
      top: 0,
      right: 40,
      bottom: 40,
    };
    let (target, rect) = painted((30, 30), &vec![255u8; 64 * 64 * 4], 128, partial);
    // SAFETY: the target DC is live and this point lies inside it.
    let pixel = unsafe { GetPixel(target.dc, rect.left + 60, rect.top + 60) };
    assert_eq!(pixel, rgb(0, 0, 0), "nothing built up over stale pixels");
  }
}
