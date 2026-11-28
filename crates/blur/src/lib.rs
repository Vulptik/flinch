//! Blur regions for screenshots, built from the frozen capture so preview and export match.
//!
//! The region is reduced to coarse cell averages with per-cell noise, then
//! smoothed. Fine detail is gone from the output, unlike a light Gaussian blur or a
//! plain mosaic, which can sometimes be matched back to the original text. The
//! soft edge lies entirely outside the area the user drew, which stays fully covered.
//!
//! A drag repaints its region every frame, so painting works only on the part of a region
//! that lands in the target, shades rows in parallel, and writes the preview's pixel order
//! directly. `patch` and `blend` are the plain form; painting must match them byte for byte.
//!
//! Its own crate so debug builds still compile it optimized: an unoptimized build cannot keep
//! up with a drag.

use std::ops::Range;

use rayon::prelude::*;

const MIN_CELL: i32 = 16;
const MAX_CELL: i32 = 64;
const CELLS_ACROSS: i32 = 4;
const NOISE: i32 = 6;
const FEATHER: f32 = 14.0;
const CORNER_RADIUS: f32 = 10.0;
/// Grows the rounded shape until its corners clear the drawn rectangle's corners.
const CORNER_CLEARANCE: f32 = 3.0;
/// How far a region's pixels reach beyond the drawn rectangle.
pub const SOFT_EDGE: i32 = 18;
/// Rows each parallel task takes at least, so small regions are not split into tiny jobs.
const ROWS_PER_TASK: usize = 16;

/// One region: two opposite corners of the drawn rectangle, and a seed that keeps its noise
/// stable between repaints and different between regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
  pub from: (i32, i32),
  pub to: (i32, i32),
  pub seed: u64,
}

/// Image-space pixels for one region, in RGBA order; alpha is the soft edge.
#[derive(Debug, PartialEq, Eq)]
pub struct Patch {
  pub left: i32,
  pub top: i32,
  pub width: i32,
  pub height: i32,
  pub rgba: Vec<u8>,
}

/// Channel order of a target buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
  /// RGBA, alpha kept from the capture.
  Rgba,
  /// The opaque BGRA a GDI device expects.
  OpaqueBgra,
}

impl Order {
  /// Where an RGB channel sits in a pixel of this order.
  fn slot(self, channel: usize) -> usize {
    match self {
      Self::Rgba => channel,
      Self::OpaqueBgra => 2 - channel,
    }
  }
}

#[derive(Clone, Copy)]
struct Drawn {
  left: f32,
  top: f32,
  right: f32,
  bottom: f32,
}

impl Drawn {
  fn coverage(self, x: f32, y: f32) -> f32 {
    let distance = self.distance(x, y);
    if distance <= 0.0 {
      return 1.0;
    }
    let amount = (1.0 - distance / FEATHER).clamp(0.0, 1.0);
    amount * amount * (3.0 - 2.0 * amount)
  }

  /// Distance outside the rounded shape; zero or less is fully covered.
  fn distance(self, x: f32, y: f32) -> f32 {
    let (half_width, half_height) = (
      (self.right - self.left) / 2.0 + CORNER_CLEARANCE,
      (self.bottom - self.top) / 2.0 + CORNER_CLEARANCE,
    );
    let across = (x - (self.left + self.right) / 2.0).abs() - (half_width - CORNER_RADIUS);
    let down = (y - (self.top + self.bottom) / 2.0).abs() - (half_height - CORNER_RADIUS);
    across.max(0.0).hypot(down.max(0.0)) + across.max(down).min(0.0) - CORNER_RADIUS
  }
}

/// A region laid out on one image: where its pixels go and how coarse its cells are.
#[derive(Clone, Copy)]
struct Shape {
  /// Image pixels the region paints, soft edge included.
  left: i32,
  top: i32,
  width: i32,
  height: i32,
  /// The drawn rectangle in image pixels: left, top, right, bottom.
  drawn: [i32; 4],
  cell: i32,
  columns: i32,
  rows: i32,
  seed: u64,
}

impl Shape {
  fn new(region: Region, image_width: i32, image_height: i32) -> Option<Self> {
    let (a, b) = (region.from, region.to);
    let (drawn_left, drawn_top) = (a.0.min(b.0), a.1.min(b.1));
    let (drawn_right, drawn_bottom) = (a.0.max(b.0), a.1.max(b.1));
    let left = (drawn_left - SOFT_EDGE).max(0);
    let top = (drawn_top - SOFT_EDGE).max(0);
    let width = (drawn_right + SOFT_EDGE).min(image_width) - left;
    let height = (drawn_bottom + SOFT_EDGE).min(image_height) - top;
    if width <= 0
      || height <= 0
      || drawn_left >= image_width
      || drawn_top >= image_height
      || drawn_right <= 0
      || drawn_bottom <= 0
    {
      return None;
    }
    let cell = ((drawn_right - drawn_left).min(drawn_bottom - drawn_top) / CELLS_ACROSS)
      .clamp(MIN_CELL, MAX_CELL);
    Some(Self {
      left,
      top,
      width,
      height,
      drawn: [drawn_left, drawn_top, drawn_right, drawn_bottom],
      cell,
      columns: (width + cell - 1) / cell,
      rows: (height + cell - 1) / cell,
      seed: region.seed,
    })
  }

  fn outline(&self) -> Drawn {
    let [left, top, right, bottom] = self.drawn.map(|edge| edge as f32);
    Drawn {
      left,
      top,
      right,
      bottom,
    }
  }

  /// Cells whose smoothing reaches the given patch pixels, along one axis.
  fn cells_for(&self, pixels: &Range<i32>, count: i32) -> Range<usize> {
    let first = spline(pixels.start, self.cell, count).0[0];
    let last = spline(pixels.end - 1, self.cell, count).0[2];
    first..last + 1
  }

  /// Shades the patch pixels `xs` × `ys` (patch coordinates, both non-empty). `rows` holds one
  /// output row per pixel row of `ys`, starting at the pixel for `xs.start`; `emit` writes one
  /// color and coverage per pixel into it.
  fn shade(
    &self,
    source: &[u8],
    image_width: i32,
    (xs, ys): (Range<i32>, Range<i32>),
    rows: Vec<&mut [u8]>,
    emit: impl Fn(&mut [u8], &mut dyn Iterator<Item = ([u8; 3], u8)>) + Sync,
  ) {
    let (cell_rows, cell_columns) = (
      self.cells_for(&ys, self.rows),
      self.cells_for(&xs, self.columns),
    );
    let cells = averages(source, image_width, self, &cell_rows, &cell_columns);
    // Smooth across at cell-row resolution, then blend three of those rows per output row.
    let line = xs.len();
    let across: Vec<_> = xs
      .clone()
      .map(|x| {
        let (indices, weights) = spline(x, self.cell, self.columns);
        (indices.map(|index| index - cell_columns.start), weights)
      })
      .collect();
    let mut smoothed = vec![[0f32; 3]; cell_rows.len() * line];
    smoothed
      .par_chunks_mut(line)
      .zip(cells.par_chunks(cell_columns.len()))
      .for_each(|(out, cells)| {
        for (pixel, (indices, weights)) in out.iter_mut().zip(&across) {
          for channel in 0..3 {
            pixel[channel] = weights[0] * cells[indices[0]][channel]
              + weights[1] * cells[indices[1]][channel]
              + weights[2] * cells[indices[2]][channel];
          }
        }
      });
    let drawn = self.outline();
    let [drawn_left, drawn_top, drawn_right, drawn_bottom] = self.drawn;
    // Pixels inside the drawn rectangle are always fully covered; only the soft edge needs
    // the rounded-shape distance.
    let covered = (drawn_left - self.left).max(0)..(drawn_right - self.left).clamp(0, self.width);
    rows
      .into_par_iter()
      .zip(ys)
      .with_min_len(ROWS_PER_TASK)
      .for_each(|(row, y)| {
        let image_y = self.top + y;
        let (indices, weights) = spline(y, self.cell, self.rows);
        let [a, b, c] = indices.map(|row| &smoothed[(row - cell_rows.start) * line..][..line]);
        let inside_row = (drawn_top..drawn_bottom).contains(&image_y);
        let mut pixels = xs.clone().enumerate().map(|(at, x)| {
          let color = std::array::from_fn(|channel| {
            let value = weights[0] * a[at][channel]
              + weights[1] * b[at][channel]
              + weights[2] * c[at][channel];
            byte(value)
          });
          let coverage = if inside_row && covered.contains(&x) {
            255
          } else {
            let coverage = drawn.coverage((self.left + x) as f32 + 0.5, image_y as f32 + 0.5);
            (coverage * 255.0).round() as u8
          };
          (color, coverage)
        });
        emit(row, &mut pixels);
      });
  }
}

/// `value.round().clamp(0.0, 255.0) as u8`, without the per-call rounding routine builds for
/// baseline x86-64 use: the fraction after truncating is exact, so halves still round up.
fn byte(value: f32) -> u8 {
  let value = value.clamp(0.0, 255.0);
  let whole = value as u8;
  whole + u8::from(value - f32::from(whole) >= 0.5)
}

fn matches(source: &[u8], width: u32, height: u32) -> bool {
  source.len() as u64 == u64::from(width) * u64::from(height) * 4
}

pub fn patch(
  source: &[u8],
  source_width: u32,
  source_height: u32,
  region: Region,
) -> Option<Patch> {
  if !matches(source, source_width, source_height) {
    return None;
  }
  let shape = Shape::new(region, source_width as i32, source_height as i32)?;
  let line = shape.width as usize * 4;
  let mut rgba = vec![0u8; line * shape.height as usize];
  shape.shade(
    source,
    source_width as i32,
    (0..shape.width, 0..shape.height),
    rgba.chunks_exact_mut(line).collect(),
    |row, pixels| {
      for (out, (color, coverage)) in row.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
        *out = [color[0], color[1], color[2], coverage];
      }
    },
  );
  Some(Patch {
    left: shape.left,
    top: shape.top,
    width: shape.width,
    height: shape.height,
    rgba,
  })
}

/// Covers `under` with `over` by `coverage`; most of a region is fully covered.
fn mix(under: &mut [u8; 4], over: [u8; 3], coverage: u8, order: Order) {
  if coverage == 0 {
    return;
  }
  for (channel, over) in over.into_iter().enumerate() {
    let slot = order.slot(channel);
    under[slot] = if coverage == 255 {
      over
    } else {
      let (over, under, coverage) = (u32::from(over), u32::from(under[slot]), u32::from(coverage));
      ((over * coverage + under * (255 - coverage) + 127) / 255) as u8
    };
  }
}

/// Blends a patch over RGBA pixels whose top left sits at `origin`. Regions blend
/// in drawing order, so one region's soft edge cannot uncover another region.
pub fn blend(target: &mut [u8], origin: (i32, i32), target_width: i32, patch: &Patch) {
  let target_height = target.len() as i32 / 4 / target_width.max(1);
  let left = patch.left.max(origin.0);
  let right = (patch.left + patch.width).min(origin.0 + target_width);
  for y in patch.top.max(origin.1)..(patch.top + patch.height).min(origin.1 + target_height) {
    for x in left..right {
      let from = ((y - patch.top) * patch.width + x - patch.left) as usize * 4;
      let to = ((y - origin.1) * target_width + x - origin.0) as usize * 4;
      let (Some(over), Some(under)) = (
        patch.rgba.get(from..from + 4),
        target
          .get_mut(to..to + 4)
          .and_then(|pixel| pixel.as_chunks_mut::<4>().0.first_mut()),
      ) else {
        continue;
      };
      mix(under, [over[0], over[1], over[2]], over[3], Order::Rgba);
    }
  }
}

/// Paints one region over a target whose top left sits at `origin`, exactly as `blend` would
/// paint its `patch`, but shading only the pixels that land in the target.
pub fn paint(
  target: &mut [u8],
  origin: (i32, i32),
  target_width: i32,
  order: Order,
  source: (&[u8], u32, u32),
  region: Region,
) {
  let (source, source_width, source_height) = source;
  if target_width <= 0 || !matches(source, source_width, source_height) {
    return;
  }
  let Some(shape) = Shape::new(region, source_width as i32, source_height as i32) else {
    return;
  };
  paint_shape(
    target,
    origin,
    target_width,
    order,
    source,
    source_width,
    &shape,
  );
}

fn paint_shape(
  target: &mut [u8],
  origin: (i32, i32),
  target_width: i32,
  order: Order,
  source: &[u8],
  source_width: u32,
  shape: &Shape,
) {
  let line = target_width as usize * 4;
  let target_height = (target.len() / line.max(1)) as i32;
  let xs = (shape.left.max(origin.0) - shape.left)
    ..((shape.left + shape.width).min(origin.0 + target_width) - shape.left);
  let ys = (shape.top.max(origin.1) - shape.top)
    ..((shape.top + shape.height).min(origin.1 + target_height) - shape.top);
  if xs.is_empty() || ys.is_empty() {
    return;
  }
  let first = (shape.top + ys.start - origin.1) as usize;
  let start = (shape.left + xs.start - origin.0) as usize * 4;
  let rows = target
    .chunks_exact_mut(line)
    .skip(first)
    .take(ys.len())
    .filter_map(|row| row.get_mut(start..))
    .collect();
  shape.shade(
    source,
    source_width as i32,
    (xs, ys),
    rows,
    |row, pixels| {
      for (under, (color, coverage)) in row.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
        mix(under, color, coverage, order);
      }
    },
  );
}

/// Quadratic B-spline taps: the three cells around a pixel and their weights.
fn spline(offset: i32, cell: i32, count: i32) -> ([usize; 3], [f32; 3]) {
  let position = (offset as f32 + 0.5) / cell as f32;
  let middle = (position as i32).min(count - 1);
  let amount = (position - middle as f32).clamp(0.0, 1.0);
  let tap = |index: i32| index.clamp(0, count - 1) as usize;
  (
    [tap(middle - 1), tap(middle), tap(middle + 1)],
    [
      0.5 * (1.0 - amount) * (1.0 - amount),
      0.5 + amount * (1.0 - amount),
      0.5 * amount * amount,
    ],
  )
}

/// Noisy averages of the cells in `rows` × `columns`, row by row.
fn averages(
  source: &[u8],
  image_width: i32,
  shape: &Shape,
  rows: &Range<usize>,
  columns: &Range<usize>,
) -> Vec<[f32; 3]> {
  let mut cells = vec![[0f32; 3]; rows.len() * columns.len()];
  cells
    .par_chunks_mut(columns.len().max(1))
    .zip(rows.clone())
    .for_each(|(out, row)| {
      for (cell, column) in out.iter_mut().zip(columns.clone()) {
        *cell = average(source, image_width, shape, row as i32, column as i32);
      }
    });
  cells
}

fn average(source: &[u8], image_width: i32, shape: &Shape, row: i32, column: i32) -> [f32; 3] {
  let cell = shape.cell;
  let (x0, y0) = (column * cell, row * cell);
  let (x1, y1) = ((x0 + cell).min(shape.width), (y0 + cell).min(shape.height));
  let mut sum = [0u64; 3];
  for y in y0..y1 {
    let start = ((shape.top + y) * image_width + shape.left + x0) as usize * 4;
    let end = start + (x1 - x0).max(0) as usize * 4;
    let Some(pixels) = source.get(start..end) else {
      continue;
    };
    for pixel in pixels.as_chunks::<4>().0 {
      for channel in 0..3 {
        sum[channel] += u64::from(pixel[channel]);
      }
    }
  }
  let count = ((x1 - x0) * (y1 - y0)).max(1) as f32;
  let noise = noise(shape.seed, (row * shape.columns + column) as u64) as f32;
  std::array::from_fn(|channel| (sum[channel] as f32 / count + noise).clamp(0.0, 255.0))
}

/// Stable per drawing, so a region does not shimmer between repaints.
fn noise(seed: u64, index: u64) -> i32 {
  let mut value =
    seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ index.wrapping_mul(0xBF58_476D_1CE4_E5B9);
  value ^= value >> 31;
  value = value.wrapping_mul(0x94D0_49BB_1331_11EB);
  value ^= value >> 29;
  (value % (NOISE as u64 * 2 + 1)) as i32 - NOISE
}

/// The frozen capture with regions blended in, for one rectangle of the preview.
pub struct Layer {
  pub left: i32,
  pub top: i32,
  pub width: i32,
  pub height: i32,
  /// Pixels in the order the layer was built for.
  pub pixels: Vec<u8>,
}

/// Builds the smallest layer holding every region inside `clip`, in `order`.
pub fn layer(
  source: &[u8],
  source_width: u32,
  source_height: u32,
  regions: impl Iterator<Item = Region>,
  clip: (i32, i32, i32, i32),
  order: Order,
) -> Option<Layer> {
  if !matches(source, source_width, source_height) {
    return None;
  }
  let shapes: Vec<Shape> = regions
    .filter_map(|region| Shape::new(region, source_width as i32, source_height as i32))
    .collect();
  let left = shapes.iter().map(|shape| shape.left).min()?.max(clip.0);
  let top = shapes.iter().map(|shape| shape.top).min()?.max(clip.1);
  let right = shapes
    .iter()
    .map(|shape| shape.left + shape.width)
    .max()?
    .min(clip.2)
    .min(source_width as i32);
  let bottom = shapes
    .iter()
    .map(|shape| shape.top + shape.height)
    .max()?
    .min(clip.3)
    .min(source_height as i32);
  if right <= left || bottom <= top {
    return None;
  }
  let (width, height) = (right - left, bottom - top);
  let line = width as usize * 4;
  let mut pixels = vec![0u8; line * height as usize];
  pixels
    .par_chunks_mut(line)
    .with_min_len(ROWS_PER_TASK)
    .enumerate()
    .for_each(|(row, out)| {
      let start = ((top as usize + row) * source_width as usize + left as usize) * 4;
      let Some(from) = source.get(start..start + line) else {
        return;
      };
      match order {
        Order::Rgba => out.copy_from_slice(from),
        Order::OpaqueBgra => {
          for (out, from) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(from.as_chunks::<4>().0)
          {
            *out = [from[2], from[1], from[0], 255];
          }
        },
      }
    });
  for shape in &shapes {
    paint_shape(
      &mut pixels,
      (left, top),
      width,
      order,
      source,
      source_width,
      shape,
    );
  }
  Some(Layer {
    left,
    top,
    width,
    height,
    pixels,
  })
}

#[cfg(test)]
mod tests;
