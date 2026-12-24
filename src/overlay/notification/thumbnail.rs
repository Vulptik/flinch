use super::types::{NOTIFICATION_THUMB_SIZE, ThumbnailImage};

/// The longest side of a capture's picture, enough for every notification service and for the
/// Recent Captures window's tile (`previews::SIDE`).
const LONGEST_SIDE: u32 = 320;
/// Notifications show the middle square, so the short side of a long strip keeps this many pixels.
const SHORTEST_SIDE: u32 = 64;

/// The size a capture is shown at in its notification; never larger than the capture.
fn picture_size(width: u32, height: u32) -> (u32, u32) {
  let scale = (f64::from(LONGEST_SIDE) / f64::from(width.max(height)))
    .max(f64::from(SHORTEST_SIDE) / f64::from(width.min(height)))
    .min(1.0);
  let side = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
  (side(width), side(height))
}

/// A small picture of a capture for its notification, made without copying the capture: a
/// screenshot of several monitors can take 100 MB, and Linux sends the picture over D-Bus. The
/// notification renderer performs the final cover-scale and centered crop.
pub fn build_thumbnail_image(rgba: &[u8], width: u32, height: u32) -> ThumbnailImage {
  let expected = u64::from(width) * u64::from(height) * 4;
  let Some(pixels) = usize::try_from(expected)
    .ok()
    .filter(|&expected| expected > 0)
    .and_then(|expected| rgba.get(..expected))
  else {
    return blank();
  };
  let size = picture_size(width, height);
  let small = if size == (width, height) {
    pixels.to_vec()
  } else {
    match crate::thumbnails::shrink(pixels, (width, height), size) {
      Ok(small) => small,
      Err(error) => {
        tracing::warn!(error = %format!("{error:#}"), "Cannot make the notification picture");
        return blank();
      },
    }
  };
  ThumbnailImage {
    rgba: small,
    width: size.0,
    height: size.1,
  }
}

fn blank() -> ThumbnailImage {
  ThumbnailImage {
    rgba: vec![0u8; (NOTIFICATION_THUMB_SIZE * NOTIFICATION_THUMB_SIZE * 4) as usize],
    width: NOTIFICATION_THUMB_SIZE,
    height: NOTIFICATION_THUMB_SIZE,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn solid_pixel(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    [r, g, b, a]
  }

  #[test]
  fn invalid_input_returns_blank_thumbnail() {
    let thumb = build_thumbnail_image(&[], 0, 0);

    assert_eq!(thumb.width, NOTIFICATION_THUMB_SIZE);
    assert_eq!(thumb.height, NOTIFICATION_THUMB_SIZE);
    assert!(thumb.rgba.iter().all(|value| *value == 0));
  }

  #[test]
  fn valid_input_preserves_original_pixels_and_dimensions() {
    let rgba = [
      solid_pixel(255, 0, 0, 255),
      solid_pixel(0, 255, 0, 255),
      solid_pixel(0, 0, 255, 255),
      solid_pixel(255, 255, 0, 255),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    let thumb = build_thumbnail_image(&rgba, 2, 2);

    assert_eq!(thumb.width, 2);
    assert_eq!(thumb.height, 2);
    assert_eq!(thumb.rgba, rgba);
  }

  #[test]
  fn a_large_capture_becomes_a_small_picture_and_a_strip_keeps_its_middle() {
    let thumb = build_thumbnail_image(&[200, 100, 50, 255].repeat(2560 * 1440), 2560, 1440);
    assert_eq!((thumb.width, thumb.height), (320, 180));
    assert_eq!(thumb.rgba, [200, 100, 50, 255].repeat(320 * 180));
    // A strip is not flattened to a single row, and nothing is ever enlarged.
    assert_eq!(picture_size(3840, 640), (384, 64));
    assert_eq!(picture_size(3840, 10), (3840, 10));
    assert_eq!(picture_size(11520, 2160), (341, 64));
    assert_eq!(picture_size(1, 1), (1, 1));
  }
}
