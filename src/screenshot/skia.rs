//! The Linux drawing renderer: paints drawings onto an RGBA crop with Skia, the engine Slint
//! already draws its windows with. It follows the Windows Direct2D renderer (`vector.rs`): the same
//! shared geometry, round strokes, clipping to each drawing's paint bounds and highlighter blend.
//! Text and numbered markers are laid out by `skia_text.rs`.

use anyhow::{Context, Result, ensure};
use skia_safe::{
  AlphaType, Canvas, Color, ColorType, ImageInfo, Paint, PathBuilder, Point, RRect, Rect, paint,
};

use super::annotations::{
  Annotation, Label, MARKER_BOX, MARKER_RADIUS, MARKER_TEXT_SIZE, MAX_ANNOTATIONS,
  TEXT_BACKGROUND_PADDING, TextAppearance, Tool, check_paintable, label_contrast,
};
use super::ink::{Ink, center_line, ink_for, luma, multiply_rows};

/// Paints `drawings` onto the `width` × `height` RGBA crop whose top-left corner sits at `origin`
/// in capture pixels. The output is opaque, as on Windows.
pub(crate) fn draw(
  rgba: &mut [u8],
  (width, height): (u32, u32),
  drawings: &[&Annotation],
  origin: (i32, i32),
) -> Result<()> {
  ensure!(
    rgba.len() == width as usize * height as usize * 4,
    "Annotated crop size does not match its pixels"
  );
  for (index, drawing) in drawings.iter().enumerate() {
    ensure!(index < MAX_ANNOTATIONS, "Annotation count budget exceeded");
    if drawing.tool == Tool::Select || drawing.points.is_empty() {
      continue;
    }
    paint(rgba, (width, height), drawing, origin)?;
  }
  for pixel in rgba.as_chunks_mut::<4>().0 {
    pixel[3] = 255;
  }
  Ok(())
}

fn paint(
  rgba: &mut [u8],
  (width, height): (u32, u32),
  annotation: &Annotation,
  origin: (i32, i32),
) -> Result<()> {
  check_paintable(annotation)?;
  let Some(bounds) = annotation.paint_bounds() else {
    return Ok(());
  };
  let (left, top, right, bottom) = (
    (bounds.left as i64 - origin.0 as i64).max(0),
    (bounds.top as i64 - origin.1 as i64).max(0),
    (bounds.right as i64 - origin.0 as i64).min(width as i64),
    (bounds.bottom as i64 - origin.1 as i64).min(height as i64),
  );
  if right <= left || bottom <= top {
    return Ok(());
  }
  ensure!(
    (right - left) * (bottom - top) <= 128 * 1024 * 1024,
    "Annotation surface budget exceeded"
  );
  let clip = (left as i32, top as i32, right as i32, bottom as i32);
  let points: Vec<Point> = annotation
    .points
    .iter()
    .map(|&(x, y)| {
      let p = super::path::world(annotation, (x as f64, y as f64));
      Point::new(
        (p.0 - origin.0 as f64) as f32,
        (p.1 - origin.1 as f64) as f32,
      )
    })
    .collect();
  let mut stroke = Paint::default();
  stroke
    .set_anti_alias(true)
    .set_color(Color::from_rgb(
      annotation.color[0],
      annotation.color[1],
      annotation.color[2],
    ))
    .set_style(paint::Style::Stroke)
    .set_stroke_width(annotation.stroke_width().max(1) as f32)
    .set_stroke_cap(paint::Cap::Round)
    .set_stroke_join(paint::Join::Round);
  if annotation.tool == Tool::Highlighter {
    return highlight(rgba, (width, height), &points, clip, &stroke);
  }
  let info = ImageInfo::new(
    (width as i32, height as i32),
    ColorType::RGBA8888,
    AlphaType::Opaque,
    None,
  );
  let mut surface = skia_safe::surfaces::wrap_pixels(&info, rgba, None, None)
    .context("Cannot prepare the annotated crop for drawing")?;
  let canvas = surface.canvas();
  canvas.clip_rect(rect(clip), None, None);
  if let (Some(label), Some(&anchor)) = (&annotation.label, points.first()) {
    return text(canvas, annotation, label, anchor, origin);
  }
  shape(canvas, annotation, &points, origin, &stroke);
  Ok(())
}

/// A text annotation or numbered marker anchored at its first point. Rotated text turns around
/// the center of its frame, as on Windows.
fn text(
  canvas: &Canvas,
  annotation: &Annotation,
  label: &Label,
  anchor: Point,
  origin: (i32, i32),
) -> Result<()> {
  if annotation.tool == Tool::Text && annotation.rotation_millidegrees != 0 {
    let (l, t, r, b) = super::shape::bounds(annotation).context("Invalid rotated text bounds")?;
    let (cx, cy) = ((l + r) / 2.0, (t + b) / 2.0);
    canvas.save();
    canvas.translate(((cx - origin.0 as f64) as f32, (cy - origin.1 as f64) as f32));
    canvas.rotate(annotation.rotation_millidegrees as f32 / 1000.0, None);
    let painted = label_at(
      canvas,
      annotation,
      label,
      Point::new((l - cx) as f32, (t - cy) as f32),
    );
    canvas.restore();
    return painted;
  }
  label_at(canvas, annotation, label, anchor)
}

/// `vector.rs` `paint_label`: a marker is a filled circle with its number in the contrast colour;
/// text sits on an optional contrast background or outline.
fn label_at(canvas: &Canvas, annotation: &Annotation, label: &Label, anchor: Point) -> Result<()> {
  let color = annotation.color;
  let contrast = label_contrast(color);
  let mut fill = Paint::default();
  fill
    .set_anti_alias(true)
    .set_style(paint::Style::Fill)
    .set_color(Color::from_rgb(color[0], color[1], color[2]));
  match label {
    Label::Number(number) => {
      canvas.draw_circle(anchor, MARKER_RADIUS, &fill);
      super::skia_text::draw(
        canvas,
        &number.to_string(),
        MARKER_TEXT_SIZE,
        MARKER_BOX,
        true,
        (anchor.x - MARKER_RADIUS, anchor.y - MARKER_RADIUS),
        contrast,
      )
    },
    Label::Text(data) => {
      match data.appearance {
        TextAppearance::Background => {
          fill.set_color(Color::from_rgb(contrast[0], contrast[1], contrast[2]));
          canvas.draw_rect(
            Rect::new(
              anchor.x - TEXT_BACKGROUND_PADDING,
              anchor.y - TEXT_BACKGROUND_PADDING,
              anchor.x + data.extent.0 as f32 + TEXT_BACKGROUND_PADDING,
              anchor.y + data.extent.1 as f32 + TEXT_BACKGROUND_PADDING,
            ),
            &fill,
          );
        },
        TextAppearance::Outline => {
          for (dx, dy) in super::annotations::TEXT_OUTLINE_OFFSETS {
            super::skia_text::draw(
              canvas,
              &data.content,
              data.size,
              data.wrap_width,
              false,
              (anchor.x + dx, anchor.y + dy),
              contrast,
            )?;
          }
        },
        TextAppearance::Plain => {},
      }
      super::skia_text::draw(
        canvas,
        &data.content,
        data.size,
        data.wrap_width,
        false,
        (anchor.x, anchor.y),
        color,
      )
    },
  }
}

fn rect((left, top, right, bottom): (i32, i32, i32, i32)) -> Rect {
  Rect::new(left as f32, top as f32, right as f32, bottom as f32)
}

/// One drawing in crop pixels, as `vector.rs` draws it.
fn shape(
  canvas: &Canvas,
  annotation: &Annotation,
  points: &[Point],
  origin: (i32, i32),
  stroke: &Paint,
) {
  let (Some(&first), Some(&last)) = (points.first(), points.last()) else {
    return;
  };
  match annotation.tool {
    Tool::Pen | Tool::Highlighter => freehand(canvas, points, stroke),
    Tool::Arrow => {
      let Some(geometry) = super::arrow::Arrow::from_annotation(annotation) else {
        return;
      };
      // As on Windows, the curve is built relative to its first point and moved as a whole, so
      // preview and export flatten the exact same curve.
      let arrow_origin = annotation.points[0];
      let convert = |p: super::arrow::Point| {
        Point::new(
          (p.0 - arrow_origin.0 as f64) as f32,
          (p.1 - arrow_origin.1 as f64) as f32,
        )
      };
      let mut shaft = PathBuilder::new();
      shaft.move_to(convert(geometry.start));
      if !annotation.curve_controls.is_empty() {
        for i in 1..annotation.points.len() {
          let p = annotation.curve_controls[i - 1][1];
          let q = annotation.curve_controls[i][0];
          let end = annotation.points[i];
          shaft.cubic_to(
            convert((p.0 as f64, p.1 as f64)),
            convert((q.0 as f64, q.1 as f64)),
            convert((end.0 as f64, end.1 as f64)),
          );
        }
      } else {
        shaft.quad_to(convert(geometry.control), convert(geometry.end));
      }
      let mut head = PathBuilder::new();
      let [a, b, c] = geometry.head(annotation.width).map(convert);
      head.move_to(a).line_to(b).line_to(c);
      canvas.save();
      canvas.translate((
        (arrow_origin.0 as f64 - origin.0 as f64) as f32,
        (arrow_origin.1 as f64 - origin.1 as f64) as f32,
      ));
      canvas.draw_path(&shaft.detach(), stroke);
      canvas.draw_path(&head.detach(), stroke);
      canvas.restore();
    },
    Tool::Rectangle | Tool::Ellipse if first.x != last.x && first.y != last.y => {
      let (a, b) = (annotation.points[0], annotation.points[1]);
      let (cx, cy) = (
        (a.0 as f64 + b.0 as f64) / 2.0,
        (a.1 as f64 + b.1 as f64) / 2.0,
      );
      let bounds = Rect::new(
        (a.0.min(b.0) as f64 - cx) as f32,
        (a.1.min(b.1) as f64 - cy) as f32,
        (a.0.max(b.0) as f64 - cx) as f32,
        (a.1.max(b.1) as f64 - cy) as f32,
      );
      canvas.save();
      canvas.translate(((cx - origin.0 as f64) as f32, (cy - origin.1 as f64) as f32));
      canvas.rotate(annotation.rotation_millidegrees as f32 / 1000.0, None);
      if annotation.tool == Tool::Rectangle {
        let radius = super::shape::radius(annotation) as f32;
        canvas.draw_rrect(RRect::new_rect_xy(bounds, radius, radius), stroke);
      } else {
        canvas.draw_oval(bounds, stroke);
      }
      canvas.restore();
    },
    _ => {},
  }
}

/// A freehand stroke; a single point is a dot as wide as the stroke.
fn freehand(canvas: &Canvas, points: &[Point], stroke: &Paint) {
  match points {
    [] => {},
    [dot] => {
      let mut fill = stroke.clone();
      fill.set_style(paint::Style::Fill);
      canvas.draw_circle(*dot, stroke.stroke_width() / 2.0, &fill);
    },
    [first, rest @ ..] => {
      let mut path = PathBuilder::new();
      path.move_to(*first);
      for point in rest {
        path.line_to(*point);
      }
      canvas.draw_path(&path.detach(), stroke);
    },
  }
}

/// A highlighter: the stroke's coverage is drawn on its own layer, then blended into the crop by
/// the shared ink rule, read from the pixels along the stroke before it lands.
fn highlight(
  rgba: &mut [u8],
  (width, height): (u32, u32),
  points: &[Point],
  clip: (i32, i32, i32, i32),
  stroke: &Paint,
) -> Result<()> {
  let line: Vec<(f32, f32)> = points.iter().map(|point| (point.x, point.y)).collect();
  let mut brightness: Vec<u32> = center_line(&line)
    .into_iter()
    .filter(|&(x, y)| (0..width as i32).contains(&x) && (0..height as i32).contains(&y))
    .map(|(x, y)| {
      let at = (y as usize * width as usize + x as usize) * 4;
      luma([rgba[at], rgba[at + 1], rgba[at + 2]])
    })
    .collect();
  brightness.sort_unstable();
  let ink = brightness
    .get(brightness.len() / 2)
    .map_or(Ink::Multiply, |&median| ink_for(median));

  let (left, top, right, bottom) = clip;
  let (layer_width, layer_height) = ((right - left) as usize, (bottom - top) as usize);
  let mut coverage = vec![0u8; layer_width * layer_height * 4];
  {
    let info = ImageInfo::new(
      (layer_width as i32, layer_height as i32),
      ColorType::RGBA8888,
      AlphaType::Premul,
      None,
    );
    let mut surface = skia_safe::surfaces::wrap_pixels(&info, &mut coverage, None, None)
      .context("Cannot prepare the highlighter layer")?;
    let canvas = surface.canvas();
    canvas.translate((-left as f32, -top as f32));
    freehand(canvas, points, stroke);
  }
  let row = layer_width * 4;
  let mut backdrop = vec![0u8; layer_width * layer_height * 4];
  for y in 0..layer_height {
    let from = ((top as usize + y) * width as usize + left as usize) * 4;
    backdrop[y * row..(y + 1) * row].copy_from_slice(&rgba[from..from + row]);
  }
  multiply_rows(
    &coverage,
    &mut backdrop,
    layer_width,
    (layer_width, layer_height),
    ink,
  )?;
  for y in 0..layer_height {
    let to = ((top as usize + y) * width as usize + left as usize) * 4;
    rgba[to..to + row].copy_from_slice(&backdrop[y * row..(y + 1) * row]);
  }
  Ok(())
}
