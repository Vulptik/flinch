//! How a highlighter stroke meets the capture under it: the ink chosen from the pixels along the
//! stroke and the blend that applies it. Platform-free; each renderer draws the stroke's coverage
//! and hands it here.

use anyhow::{Result, ensure};

/// How a highlighter stroke meets the capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ink {
  /// Light pages: the capture is multiplied by the ink, so dark text stays dark.
  Multiply,
  /// Dark pages: the capture is screened with a dimmed ink, so the background takes a deep tint
  /// of it and light text stays light. Multiply could only darken an already dark page.
  Lighten,
}

/// Center-line samples a highlighter reads to pick its ink.
pub(crate) const INK_SAMPLES: usize = 256;
/// Median brightness below which a stroke sits on a dark page.
pub(crate) const DARK_LUMA: u32 = 110;
/// How strongly the ink lightens a dark page, out of 255: black under yellow turns dark gold.
pub(crate) const LIGHTEN: u32 = 128;

/// Rec. 709 brightness, 0–255.
pub(crate) fn luma([red, green, blue]: [u8; 3]) -> u32 {
  (54 * u32::from(red) + 183 * u32::from(green) + 19 * u32::from(blue)) / 256
}

pub(crate) fn ink_for(median: u32) -> Ink {
  if median < DARK_LUMA {
    Ink::Lighten
  } else {
    Ink::Multiply
  }
}

/// Up to `INK_SAMPLES` evenly spaced whole pixels along a stroke, both ends included.
pub(crate) fn center_line(points: &[(f32, f32)]) -> Vec<(i32, i32)> {
  let pixel = |point: (f32, f32)| (point.0.floor() as i32, point.1.floor() as i32);
  let Some((&first, rest)) = points.split_first() else {
    return Vec::new();
  };
  let length: f32 = points
    .windows(2)
    .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
    .sum();
  let step = (length / (INK_SAMPLES - 1) as f32).max(1.0);
  let mut samples = vec![pixel(first)];
  let (mut previous, mut carried) = (first, 0.0f32);
  for &point in rest {
    let span = (point.0 - previous.0).hypot(point.1 - previous.1);
    let mut along = step - carried;
    while along <= span && samples.len() < INK_SAMPLES - 1 {
      let amount = along / span;
      samples.push(pixel((
        previous.0 + (point.0 - previous.0) * amount,
        previous.1 + (point.1 - previous.1) * amount,
      )));
      along += step;
    }
    carried = (carried + span) % step;
    previous = point;
  }
  if points.len() > 1 && samples.last() != Some(&pixel(previous)) {
    samples.push(pixel(previous));
  }
  samples
}

/// `stroke` is premultiplied BGRA coverage. Multiply replaces `backdrop` with backdrop × stroke
/// color, mixed by coverage: `backdrop × (255 − alpha + premultiplied) / 255`. Lighten screens it
/// with the premultiplied color dimmed by `LIGHTEN`: `255 − (255 − backdrop) × (255 − ink) / 255`.
/// Backdrop alpha is kept.
pub(crate) fn multiply_rows(
  stroke: &[u8],
  backdrop: &mut [u8],
  stride: usize,
  (width, height): (usize, usize),
  ink_mode: Ink,
) -> Result<()> {
  ensure!(width <= stride, "Highlighter row exceeds its tile");
  for row in 0..height {
    let start = row * stride * 4;
    let end = start + width * 4;
    let (Some(stroke), Some(backdrop)) = (stroke.get(start..end), backdrop.get_mut(start..end))
    else {
      anyhow::bail!("Highlighter rows exceed their tile");
    };
    for (ink, pixel) in stroke
      .as_chunks::<4>()
      .0
      .iter()
      .zip(backdrop.as_chunks_mut::<4>().0)
    {
      let coverage = ink[3] as u32;
      if coverage == 0 {
        continue;
      }
      for channel in 0..3 {
        let under = pixel[channel] as u32;
        let color = (ink[channel] as u32).min(coverage);
        pixel[channel] = match ink_mode {
          Ink::Multiply => (under * (255 - coverage + color) + 127) / 255,
          Ink::Lighten => {
            let tint = (color * LIGHTEN + 127) / 255;
            255 - ((255 - under) * (255 - tint) + 127) / 255
          },
        } as u8;
      }
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn multiply_scales_the_backdrop_by_coverage_and_keeps_its_alpha() {
    // One row of four pixels in a stride of five: none, full, half and full-black coverage.
    let mut stroke = vec![0u8; 5 * 4];
    stroke[4..8].copy_from_slice(&[21, 204, 250, 255]);
    stroke[8..12].copy_from_slice(&[10, 102, 125, 128]);
    stroke[12..16].copy_from_slice(&[0, 0, 0, 255]);
    let mut backdrop = [200u8, 200, 200, 255].repeat(5);
    backdrop[16..20].copy_from_slice(&[9, 9, 9, 7]);
    multiply_rows(&stroke, &mut backdrop, 5, (4, 1), Ink::Multiply).expect("multiply");
    assert_eq!(
      &backdrop[0..4],
      &[200, 200, 200, 255],
      "no coverage, no change"
    );
    assert_eq!(
      &backdrop[4..8],
      &[16, 160, 196, 255],
      "full coverage multiplies"
    );
    assert_eq!(
      &backdrop[8..12],
      &[107, 180, 198, 255],
      "half coverage mixes"
    );
    assert_eq!(&backdrop[12..16], &[0, 0, 0, 255], "black ink stays black");
    assert_eq!(
      &backdrop[16..20],
      &[9, 9, 9, 7],
      "pixels past the width are left alone"
    );
    assert!(multiply_rows(&stroke, &mut backdrop, 5, (6, 1), Ink::Multiply).is_err());
    assert!(multiply_rows(&stroke, &mut backdrop, 5, (4, 2), Ink::Multiply).is_err());
  }

  #[test]
  fn lighten_tints_a_dark_backdrop_and_keeps_light_text_light() {
    // Full yellow coverage over a dark pixel, white text, nothing and half coverage.
    let mut stroke = vec![0u8; 4 * 4];
    stroke[0..4].copy_from_slice(&[0, 220, 255, 255]);
    stroke[4..8].copy_from_slice(&[0, 220, 255, 255]);
    stroke[12..16].copy_from_slice(&[0, 110, 128, 128]);
    let mut backdrop = [28u8, 28, 31, 255].repeat(4);
    backdrop[4..8].copy_from_slice(&[255, 255, 255, 255]);
    multiply_rows(&stroke, &mut backdrop, 4, (4, 1), Ink::Lighten).expect("lighten");
    assert_eq!(
      &backdrop[0..4],
      &[28, 126, 143, 255],
      "dark turns deep gold"
    );
    assert_eq!(&backdrop[4..8], &[255; 4], "white text stays white");
    assert_eq!(
      &backdrop[8..12],
      &[28, 28, 31, 255],
      "no coverage, no change"
    );
    assert!(
      backdrop[13] > 28 && backdrop[13] < 126,
      "half coverage tints half"
    );
    assert_eq!(luma([255, 255, 255]), 255);
    assert_eq!(luma([0, 0, 0]), 0);
    assert_eq!(ink_for(DARK_LUMA - 1), Ink::Lighten);
    assert_eq!(ink_for(DARK_LUMA), Ink::Multiply);
  }

  #[test]
  fn center_lines_sample_evenly_from_end_to_end() {
    let at = |x: f32, y: f32| (x, y);
    assert!(center_line(&[]).is_empty());
    assert_eq!(center_line(&[at(4.5, 7.2)]), [(4, 7)]);
    let short = center_line(&[at(0.0, 0.0), at(10.0, 0.0)]);
    assert_eq!(short, (0..=10).map(|x| (x, 0)).collect::<Vec<_>>());
    let long = center_line(&[at(0.0, 0.0), at(500.0, 0.0), at(500.0, 500.0)]);
    assert!(long.len() <= INK_SAMPLES && long.len() >= INK_SAMPLES - 2);
    assert_eq!(long.first(), Some(&(0, 0)));
    assert_eq!(long.last(), Some(&(500, 500)));
    // Every sample lies on the stroke, spaced about 1000 / 255 px apart.
    assert!(
      long
        .iter()
        .all(|&(x, y)| y == 0 || (499..=500).contains(&x))
    );
    assert!(long.windows(2).all(|pair| {
      let gap = (pair[1].0 - pair[0].0).abs() + (pair[1].1 - pair[0].1).abs();
      (1..=6).contains(&gap)
    }));
  }
}
