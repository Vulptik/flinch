//! The shared recording toolbar, on Linux and macOS, and the pins on Linux, painted with Skia:
//! Inter as on the settings windows, and the same Fluent icon outlines the Windows toolbar draws.

use anyhow::{Context, Result, anyhow};
use skia_safe::{
  Canvas, Font, FontArguments, FontMgr, FourByteTag, Paint, Path, RRect, Rect, Typeface,
  font_arguments::{VariationPosition, variation_position::Coordinate},
};

use crate::overlay::constants::PANEL_RADIUS;
use crate::overlay::palette;
use crate::overlay::recording_bar::{MeasureText, ToolbarCanvas, ToolbarIcon};
use crate::overlay::text_style::TextStyle;
use crate::screenshot::annotations::RECT;

/// The typefaces and icon outlines the toolbar paints with, made once per toolbar.
pub(crate) struct Kit {
  regular: Typeface,
  semibold: Typeface,
  icons: Vec<(ToolbarIcon, Path, f32)>,
}

impl Kit {
  pub(crate) fn new() -> Result<Self> {
    let regular = FontMgr::new()
      .new_from_data(
        skia_safe::Data::new_copy(crate::screenshot::skia_text::INTER),
        None,
      )
      .ok_or_else(|| anyhow!("Cannot load the Inter font"))?;
    let weight = [Coordinate {
      axis: FourByteTag::from_chars('w', 'g', 'h', 't'),
      value: 600.0,
    }];
    let semibold = regular
      .clone_with_arguments(&FontArguments::new().set_variation_design_position(
        VariationPosition {
          coordinates: &weight,
        },
      ))
      .unwrap_or_else(|| regular.clone());
    macro_rules! fluent {
      ($file:literal) => {
        include_str!(concat!("../../resources/icons/fluent/", $file))
      };
    }
    let icons = [
      (
        ToolbarIcon::Grip,
        fluent!("re_order_dots_vertical_20_regular.svg"),
      ),
      (ToolbarIcon::Microphone, fluent!("mic_20_filled.svg")),
      (
        ToolbarIcon::MicrophoneMuted,
        fluent!("mic_off_20_filled.svg"),
      ),
      (ToolbarIcon::Pause, fluent!("pause_20_filled.svg")),
      (ToolbarIcon::Resume, fluent!("play_20_filled.svg")),
      (ToolbarIcon::Stop, fluent!("stop_20_filled.svg")),
    ]
    .into_iter()
    .map(|(icon, svg)| {
      let (path, size) = outline(svg).with_context(|| format!("Icon {icon:?}"))?;
      Ok((icon, path, size))
    })
    .collect::<Result<Vec<_>>>()?;
    Ok(Self {
      regular,
      semibold,
      icons,
    })
  }

  fn font(&self, style: TextStyle) -> Font {
    Font::from_typeface(
      if style.semibold {
        &self.semibold
      } else {
        &self.regular
      },
      style.size,
    )
  }
}

impl MeasureText for Kit {
  fn measure_text(&mut self, label: &str, style: TextStyle) -> Result<f32> {
    Ok(self.font(style).measure_str(label, None).0)
  }
}

/// The icon's one path and its square view box size.
fn outline(svg: &str) -> Result<(Path, f32)> {
  let attribute = |name: &str| -> Result<&str> {
    let start = svg
      .find(&format!("{name}=\""))
      .ok_or_else(|| anyhow!("No {name}"))?
      + name.len()
      + 2;
    let length = svg[start..]
      .find('"')
      .ok_or_else(|| anyhow!("Unclosed {name}"))?;
    Ok(&svg[start..start + length])
  };
  let size = attribute("viewBox")?
    .split_whitespace()
    .nth(2)
    .and_then(|value| value.parse::<f32>().ok())
    .ok_or_else(|| anyhow!("Unreadable view box"))?;
  let path = Path::from_svg(attribute("d")?).ok_or_else(|| anyhow!("Unreadable path"))?;
  Ok((path, size))
}

/// Paints onto a Skia canvas in logical pixels.
pub(crate) struct SkiaCanvas<'a> {
  pub(crate) canvas: &'a Canvas,
  pub(crate) kit: &'a mut Kit,
}

fn rect(rect: RECT) -> Rect {
  Rect::from_ltrb(
    rect.left as f32,
    rect.top as f32,
    rect.right as f32,
    rect.bottom as f32,
  )
}

fn paint(color: [u8; 3], alpha: u8, antialias: bool) -> Paint {
  let mut paint = Paint::default();
  paint.set_argb(alpha, color[0], color[1], color[2]);
  paint.set_anti_alias(antialias);
  paint
}

impl MeasureText for SkiaCanvas<'_> {
  fn measure_text(&mut self, label: &str, style: TextStyle) -> Result<f32> {
    self.kit.measure_text(label, style)
  }
}

impl ToolbarCanvas for SkiaCanvas<'_> {
  fn panel(&mut self, bounds: RECT) -> Result<()> {
    self.rounded(bounds, PANEL_RADIUS, palette::OUTLINE, 255)?;
    self.rounded(
      RECT {
        left: bounds.left + 1,
        top: bounds.top + 1,
        right: bounds.right - 1,
        bottom: bounds.bottom - 1,
      },
      PANEL_RADIUS - 1.0,
      palette::SURFACE,
      255,
    )
  }

  fn rounded(&mut self, bounds: RECT, radius: f32, color: [u8; 3], alpha: u8) -> Result<()> {
    self.canvas.draw_rrect(
      RRect::new_rect_xy(rect(bounds), radius, radius),
      &paint(color, alpha, true),
    );
    Ok(())
  }

  fn fill(&mut self, bounds: RECT, color: [u8; 3]) -> Result<()> {
    self
      .canvas
      .draw_rect(rect(bounds), &paint(color, 255, false));
    Ok(())
  }

  fn icon(&mut self, bounds: RECT, icon: ToolbarIcon, color: [u8; 3]) -> Result<()> {
    let (_, path, size) = self
      .kit
      .icons
      .iter()
      .find(|(known, ..)| *known == icon)
      .ok_or_else(|| anyhow!("No outline for {icon:?}"))?;
    let x = (bounds.left + bounds.right) as f32 / 2.0 - size / 2.0;
    let y = (bounds.top + bounds.bottom) as f32 / 2.0 - size / 2.0;
    self.canvas.save();
    self.canvas.translate((x, y));
    self.canvas.draw_path(path, &paint(color, 255, true));
    self.canvas.restore();
    Ok(())
  }

  fn text(&mut self, bounds: RECT, label: &str, style: TextStyle, color: [u8; 3]) -> Result<()> {
    let font = self.kit.font(style);
    let width = (bounds.right - bounds.left) as f32;
    let fitted = fit(&font, label, width);
    let measured = font.measure_str(&fitted, None).0;
    let x = if style.leading {
      bounds.left as f32
    } else {
      bounds.left as f32 + (width - measured) / 2.0
    };
    // Centered on the line's ascent and descent, as a centered paragraph sits.
    let (_, metrics) = font.metrics();
    let y = (bounds.top + bounds.bottom) as f32 / 2.0 - (metrics.ascent + metrics.descent) / 2.0;
    self.canvas.save();
    self.canvas.clip_rect(rect(bounds), None, true);
    self
      .canvas
      .draw_str(&fitted, (x, y), &font, &paint(color, 255, true));
    self.canvas.restore();
    Ok(())
  }
}

/// `label`, trimmed by characters with an ellipsis until it fits in `width`.
fn fit(font: &Font, label: &str, width: f32) -> String {
  if font.measure_str(label, None).0 <= width {
    return label.to_string();
  }
  let mut kept: Vec<char> = label.chars().collect();
  while !kept.is_empty() {
    kept.pop();
    let trimmed: String = kept.iter().collect::<String>() + "…";
    if font.measure_str(&trimmed, None).0 <= width {
      return trimmed;
    }
  }
  String::new()
}

/// Premultiplied BGRA rows, as `wl_shm`'s ARGB8888 lays them out in memory.
#[cfg(target_os = "linux")]
pub(crate) fn image_info(width: i32, height: i32) -> skia_safe::ImageInfo {
  skia_safe::ImageInfo::new(
    (width, height),
    skia_safe::ColorType::BGRA8888,
    skia_safe::AlphaType::Premul,
    None,
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_icon_outline_and_both_weights_load() {
    let mut kit = Kit::new().unwrap();
    assert_eq!(kit.icons.len(), 6);
    assert!(
      kit
        .icons
        .iter()
        .all(|(_, path, size)| *size == 20.0 && !path.is_empty())
    );
    let regular = kit.measure_text("Pause", TextStyle::LABEL).unwrap();
    let bold = kit
      .measure_text(
        "Pause",
        TextStyle {
          semibold: true,
          ..TextStyle::LABEL
        },
      )
      .unwrap();
    assert!(regular > 10.0 && bold >= regular);
    let font = kit.font(TextStyle::LABEL);
    assert_eq!(fit(&font, "Pause", 100.0), "Pause");
    assert!(fit(&font, "Pause", 20.0).ends_with('…'));
  }
}
