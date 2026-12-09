//! A pin's pixels: its frame (a thin outline around the image and a soft shadow in the margin
//! around it), drawn by the Windows and Linux pin windows, and the image scaled to its zoom, shown
//! by the Linux and macOS ones (macOS gives its pin windows the system's shadow).

/// Shadow width at 100% scaling.
#[cfg(any(windows, target_os = "linux"))]
const SHADOW: i32 = 12;
#[cfg(any(windows, target_os = "linux"))]
const SHADOW_ALPHA: f32 = 70.0;
/// A thin gray ring separates the pin from a background of the same color, dark or light.
pub(crate) const OUTLINE_GRAY: u8 = 128;
pub(crate) const OUTLINE_ALPHA: u8 = 80;

/// Shadow width for a monitor's DPI.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn margin(dpi: u32) -> i32 {
  (SHADOW * dpi.clamp(96, 480) as i32 + 48) / 96
}

/// Writes the window pixels, premultiplied BGRA: the image at (`margin`, `margin`), a thin
/// outline around it and a soft shadow, slightly lower, in the margin.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn compose(pixels: &mut [u8], image: &[u8], width: u32, height: u32, margin: i32) {
  let (w, h, m) = (width as i32, height as i32, margin);
  let stride = w + 2 * m;
  let drop = shadow_drop(m);
  for y in 0..h + 2 * m {
    for x in 0..stride {
      let target = ((y * stride + x) * 4) as usize;
      let (ix, iy) = (x - m, y - m);
      if (0..w).contains(&ix) && (0..h).contains(&iy) {
        let source = ((iy * w + ix) * 4) as usize;
        let [r, g, b, a] = [
          image[source],
          image[source + 1],
          image[source + 2],
          image[source + 3],
        ];
        let premultiply = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        pixels[target..target + 4].copy_from_slice(&[
          premultiply(b),
          premultiply(g),
          premultiply(r),
          a,
        ]);
        continue;
      }
      let outside =
        |position: i32, low: i32, high: i32| (low - position).max(position - high).max(0);
      let ring = outside(ix, 0, w - 1).max(outside(iy, 0, h - 1));
      let dx = outside(ix, 0, w - 1) as f32;
      let dy = outside(iy - drop, 0, h - 1) as f32;
      let distance = (dx * dx + dy * dy).sqrt();
      let falloff = (1.0 - distance / m.max(1) as f32).max(0.0);
      let shadow = (SHADOW_ALPHA * falloff * falloff).round() as u8;
      let pixel = if ring == 1 {
        let gray = ((u16::from(OUTLINE_GRAY) * u16::from(OUTLINE_ALPHA) + 127) / 255) as u8;
        [gray, gray, gray, OUTLINE_ALPHA.max(shadow)]
      } else {
        [0, 0, 0, shadow]
      };
      pixels[target..target + 4].copy_from_slice(&pixel);
    }
  }
}

/// How much lower than the image its shadow falls.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn shadow_drop(margin: i32) -> i32 {
  (margin / 4).max(1)
}

/// Resizes straight RGBA: nearest pixel when enlarging and the average of each covered block when
/// shrinking: the image a Linux or macOS pin shows at its zoom, and the reference the Windows pin's GPU
/// scaling is measured against.
#[cfg(any(test, not(windows)))]
pub(crate) fn scale(
  source: &[u8],
  width: u32,
  height: u32,
  to_width: u32,
  to_height: u32,
) -> Vec<u8> {
  let (w, h, tw, th) = (
    width as usize,
    height as usize,
    to_width as usize,
    to_height as usize,
  );
  if (w, h) == (tw, th) {
    return source.to_vec();
  }
  let mut out = vec![0u8; tw * th * 4];
  let span = |index: usize, from: usize, to: usize| {
    let start = index * from / to;
    let end = ((index + 1) * from / to).max(start + 1).min(from);
    (start, end)
  };
  for y in 0..th {
    let (top, bottom) = span(y, h, th);
    for x in 0..tw {
      let (left, right) = span(x, w, tw);
      let mut sum = [0u32; 4];
      for row in top..bottom {
        let base = row * w * 4;
        for column in left..right {
          let pixel = &source[base + column * 4..base + column * 4 + 4];
          for channel in 0..4 {
            sum[channel] += u32::from(pixel[channel]);
          }
        }
      }
      let count = ((bottom - top) * (right - left)) as u32;
      let target = (y * tw + x) * 4;
      for channel in 0..4 {
        out[target + channel] = ((sum[channel] + count / 2) / count) as u8;
      }
    }
  }
  out
}
