//! A whole-desktop screenshot from per-display copies, on Linux and macOS: each copy is placed at
//! its monitor in Flinch's desktop space (`monitors::desktop`) and the copies become one image.

use anyhow::{Context, Result, anyhow};

/// The desktop's origin and size in physical pixels, and its RGBA pixels.
pub(super) type Desktop = (i32, i32, u32, u32, Vec<u8>);

/// One display's pixels, upright.
pub(super) struct Shot {
  pub(super) width: u32,
  pub(super) height: u32,
  pub(super) rgba: Vec<u8>,
}

/// Each copy at its monitor's place in the desktop space, resized to it when its output is at a
/// lower scale than the desktop's (`monitors::desktop`).
pub(super) fn place(shots: Vec<(Option<String>, Shot)>) -> Result<Vec<(i32, i32, Shot)>> {
  if let [(_, _)] = shots.as_slice() {
    return Ok(shots.into_iter().map(|(_, shot)| (0, 0, shot)).collect());
  }
  let monitors = crate::monitors::named_monitors().map_err(|error| anyhow!(error))?;
  shots
    .into_iter()
    .map(|(name, shot)| {
      let name = name.context("An output has no name to place it by")?;
      let (_, monitor) = monitors
        .iter()
        .find(|(output, _)| output.as_deref() == Some(name.as_str()))
        .with_context(|| format!("Output {name} is not on the desktop"))?;
      Ok((
        monitor.x,
        monitor.y,
        resample(shot, monitor.width, monitor.height),
      ))
    })
    .collect()
}

/// `shot` at `width` x `height`, each pixel copied from the nearest source pixel so no colour is
/// invented (the Color Picker reads these); a copy already that size is kept as it is.
fn resample(shot: Shot, width: u32, height: u32) -> Shot {
  if (shot.width, shot.height) == (width, height) || shot.width == 0 || shot.height == 0 {
    return shot;
  }
  let nearest = |target: u32, to: u32, from: u32| {
    ((u64::from(target) * 2 + 1) * u64::from(from) / (u64::from(to) * 2)) as usize
  };
  let columns: Vec<usize> = (0..width)
    .map(|column| nearest(column, width, shot.width) * 4)
    .collect();
  let line = shot.width as usize * 4;
  let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
  for row in 0..height {
    let source = &shot.rgba[nearest(row, height, shot.height) * line..][..line];
    for column in &columns {
      rgba.extend_from_slice(&source[*column..*column + 4]);
    }
  }
  Shot {
    width,
    height,
    rgba,
  }
}

/// One image covering every placed copy; gaps between monitors stay black.
pub(super) fn stitch(mut placed: Vec<(i32, i32, Shot)>) -> Desktop {
  if placed.len() == 1
    && let Some((x, y, shot)) = placed.pop()
  {
    return (x, y, shot.width, shot.height, shot.rgba);
  }
  let left = placed.iter().map(|(x, _, _)| *x).min().unwrap_or(0);
  let top = placed.iter().map(|(_, y, _)| *y).min().unwrap_or(0);
  let right = placed
    .iter()
    .map(|(x, _, shot)| x + shot.width as i32)
    .max()
    .unwrap_or(0);
  let bottom = placed
    .iter()
    .map(|(_, y, shot)| y + shot.height as i32)
    .max()
    .unwrap_or(0);
  let (width, height) = ((right - left).max(0) as u32, (bottom - top).max(0) as u32);
  let mut rgba = vec![0u8; width as usize * height as usize * 4];
  for chunk in rgba.as_chunks_mut::<4>().0 {
    chunk[3] = 255;
  }
  for (x, y, shot) in &placed {
    let (column, row) = ((x - left) as usize, (y - top) as usize);
    let line = shot.width as usize * 4;
    for source_row in 0..shot.height as usize {
      let target = ((row + source_row) * width as usize + column) * 4;
      let source = source_row * line;
      rgba[target..target + line].copy_from_slice(&shot.rgba[source..source + line]);
    }
  }
  (left, top, width, height, rgba)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn outputs_are_stitched_at_their_places_with_black_gaps() {
    let shot = |width, height, value: u8| Shot {
      width,
      height,
      rgba: [value, value, value, 255].repeat((width * height) as usize),
    };
    let (x, y, width, height, rgba) = stitch(vec![(0, 0, shot(2, 1, 10)), (3, 1, shot(1, 1, 20))]);
    assert_eq!((x, y, width, height), (0, 0, 4, 2));
    let pixel = |column: usize, row: usize| rgba[(row * 4 + column) * 4];
    assert_eq!((pixel(0, 0), pixel(1, 0), pixel(2, 0)), (10, 10, 0));
    assert_eq!((pixel(3, 1), pixel(0, 1)), (20, 0));
    // One output keeps its own place and pixels.
    let (x, y, width, height, _) = stitch(vec![(-1920, 0, shot(2, 2, 1))]);
    assert_eq!((x, y, width, height), (-1920, 0, 2, 2));
  }

  #[test]
  fn a_lower_scale_copy_is_enlarged_without_new_colours() {
    let shot = Shot {
      width: 2,
      height: 1,
      rgba: vec![10, 10, 10, 255, 20, 20, 20, 255],
    };
    let big = resample(shot, 4, 2);
    let values: Vec<u8> = big.rgba.chunks(4).map(|pixel| pixel[0]).collect();
    assert_eq!(values, [10, 10, 20, 20, 10, 10, 20, 20]);
    let same = resample(big, 4, 2);
    assert_eq!((same.width, same.height, same.rgba.len()), (4, 2, 32));
  }
}
