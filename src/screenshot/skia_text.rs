//! Linux annotation text: parley lays it out (shaping, wrapping and font fallback, with Inter first
//! and the system fonts after it) and Skia draws the glyphs. Measuring and painting share one
//! layout, as `text.rs` does with DirectWrite on Windows.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow, ensure};
use parley::{
  Alignment, AlignmentOptions, FontContext, FontData, FontFamily, Layout, LayoutContext,
  OverflowWrap, PositionedLayoutItem, StyleProperty, fontique,
};

use super::annotations::{TextAppearance, TextData};

/// The settings typography, also embedded for the settings windows (`crates/settings/ui/fonts`).
pub(crate) const INTER: &[u8] =
  include_bytes!("../../crates/settings/ui/fonts/Inter-VariableFont.ttf");
const MAX_HEIGHT: f32 = 262_144.0;

struct Fonts {
  fonts: FontContext,
  layouts: LayoutContext<()>,
  typefaces: HashMap<(u64, u32, u64), Option<skia_safe::Typeface>>,
}

/// One font context for the process: discovering the system fonts is the slow part.
fn fonts() -> &'static Mutex<Fonts> {
  static FONTS: OnceLock<Mutex<Fonts>> = OnceLock::new();
  FONTS.get_or_init(|| {
    let mut fonts = FontContext::new();
    fonts
      .collection
      .register_fonts(fontique::Blob::new(Arc::new(INTER)), None);
    Mutex::new(Fonts {
      fonts,
      layouts: LayoutContext::new(),
      typefaces: HashMap::new(),
    })
  })
}

thread_local! {
  /// Skia font managers stay on the thread that made them.
  static FONT_MANAGER: skia_safe::FontMgr = skia_safe::FontMgr::new();
}

fn with_fonts<T>(work: impl FnOnce(&mut Fonts) -> Result<T>) -> Result<T> {
  let mut fonts = fonts()
    .lock()
    .map_err(|_| anyhow!("Annotation font state poisoned"))?;
  work(&mut fonts)
}

/// Text annotations wrap at `width` and break long words when they must; numbered markers stay
/// on one line, centered in their circle.
fn layout(
  fonts: &mut Fonts,
  content: &str,
  size: i32,
  width: i32,
  centered: bool,
) -> Result<Layout<()>> {
  ensure!((12..=64).contains(&size), "Invalid annotation font size");
  ensure!(
    content.chars().count() <= 2048 && (1..=8192).contains(&width),
    "Invalid annotation text layout"
  );
  let mut builder = fonts
    .layouts
    .ranged_builder(&mut fonts.fonts, content, 1.0, false);
  builder.push_default(StyleProperty::FontFamily(FontFamily::from("Inter")));
  builder.push_default(StyleProperty::FontSize(size as f32));
  if !centered {
    builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
  }
  let mut layout = builder.build(content);
  layout.break_all_lines(Some(width as f32));
  layout.align(
    if centered {
      Alignment::Center
    } else {
      Alignment::Start
    },
    AlignmentOptions::default(),
  );
  Ok(layout)
}

pub(super) fn measure_text(content: String, size: i32, wrap_width: i32) -> Result<TextData> {
  let (width, height) = with_fonts(|fonts| {
    let layout = layout(fonts, &content, size, wrap_width, false)?;
    Ok((layout.full_width(), layout.height()))
  })?;
  ensure!(
    width.is_finite() && height.is_finite() && height <= MAX_HEIGHT,
    "Annotation text exceeds layout budget"
  );
  Ok(TextData {
    content,
    size,
    wrap_width,
    extent: (width.ceil().max(1.0) as i32, height.ceil().max(1.0) as i32),
    appearance: TextAppearance::Plain,
  })
}

/// Draws `content` with its top-left corner at `at`. A centered layout is a numbered marker:
/// its line is centered in the marker's `MARKER_BOX` square that starts at `at`.
pub(super) fn draw(
  canvas: &skia_safe::Canvas,
  content: &str,
  size: i32,
  width: i32,
  centered: bool,
  at: (f32, f32),
  color: [u8; 3],
) -> Result<()> {
  with_fonts(|fonts| {
    let layout = layout(fonts, content, size, width, centered)?;
    let top = if centered {
      at.1 + (super::annotations::MARKER_BOX as f32 - layout.height()) / 2.0
    } else {
      at.1
    };
    let mut paint = skia_safe::Paint::default();
    paint
      .set_anti_alias(true)
      .set_color(skia_safe::Color::from_rgb(color[0], color[1], color[2]));
    for line in layout.lines() {
      for item in line.items() {
        let PositionedLayoutItem::GlyphRun(run) = item else {
          continue;
        };
        let synthesis = run.run().synthesis();
        let Some(typeface) = typeface(fonts, run.run().font(), &synthesis) else {
          tracing::warn!("Cannot load a font for annotation text; skipping its glyphs");
          continue;
        };
        let mut font = skia_safe::Font::from_typeface(typeface, run.run().font_size());
        font
          .set_subpixel(true)
          .set_edging(skia_safe::font::Edging::AntiAlias);
        if synthesis.embolden() {
          font.set_embolden(true);
        }
        let (glyphs, positions): (Vec<skia_safe::GlyphId>, Vec<skia_safe::Point>) = run
          .positioned_glyphs()
          .map(|glyph| {
            (
              glyph.id as skia_safe::GlyphId,
              skia_safe::Point::new(at.0 + glyph.x, top + glyph.y),
            )
          })
          .unzip();
        canvas.draw_glyphs_at(
          &glyphs,
          skia_safe::canvas::GlyphPositions::Points(&positions),
          skia_safe::Point::default(),
          &font,
          &paint,
        );
      }
    }
    Ok(())
  })
}

/// The Skia typeface for one parley font, with the run's variation settings applied.
fn typeface(
  fonts: &mut Fonts,
  font: &FontData,
  synthesis: &fontique::Synthesis,
) -> Option<skia_safe::Typeface> {
  let variations = synthesis.variation_settings();
  let mut hasher = std::collections::hash_map::DefaultHasher::new();
  for &(tag, value) in variations {
    tag.to_be_bytes().hash(&mut hasher);
    value.to_bits().hash(&mut hasher);
  }
  let key = (font.data.id(), font.index, hasher.finish());
  if let Some(cached) = fonts.typefaces.get(&key) {
    return cached.clone();
  }
  let base = FONT_MANAGER
    .with(|manager| manager.new_from_data(skia_safe::Data::new_copy(font.data.data()), font.index));
  let typeface = if variations.is_empty() {
    base
  } else {
    base.map(|base| {
      let coordinates: Vec<skia_safe::font_arguments::variation_position::Coordinate> = variations
        .iter()
        .map(
          |&(tag, value)| skia_safe::font_arguments::variation_position::Coordinate {
            axis: skia_safe::FourByteTag::new(u32::from_be_bytes(tag.to_be_bytes())),
            value,
          },
        )
        .collect();
      let arguments = skia_safe::FontArguments::new().set_variation_design_position(
        skia_safe::font_arguments::VariationPosition {
          coordinates: &coordinates,
        },
      );
      base.clone_with_arguments(&arguments).unwrap_or(base)
    })
  };
  fonts.typefaces.insert(key, typeface.clone());
  typeface
}
