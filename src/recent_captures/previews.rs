//! Small pictures of the listed captures for the Recent Captures window. Each one is written when
//! its capture is saved, from the pixels Flinch already has, so the window never decodes a full
//! image or a video to draw a tile. A capture saved without pixels (or listed before previews
//! existed) gets one the first time the window shows it. Previews live in `recent-previews`
//! beside the list and leave with their entry; only the newest captures keep theirs.

use super::RecentCapture;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The longest side of a preview, in pixels: a tile at twice the normal scale.
pub(crate) const SIDE: u32 = 320;
const FOLDER: &str = "recent-previews";

/// Pixels of a capture just saved.
pub(crate) struct Source {
  pub rgba: Arc<Vec<u8>>,
  pub width: u32,
  pub height: u32,
  /// Recording thumbnails come premultiplied; screenshots do not.
  pub premultiplied: bool,
}

/// The preview folder beside the list file.
pub(super) fn folder(store: &Path) -> Option<PathBuf> {
  store.parent().map(|directory| directory.join(FOLDER))
}

/// One file per capture and save time, so a capture saved again under the same name gets a new
/// picture.
pub(crate) fn file(folder: &Path, capture: &RecentCapture) -> PathBuf {
  folder.join(format!("{:016x}.png", key(capture)))
}

/// FNV-1a over the path and save time: stable across runs and Rust versions.
fn key(capture: &RecentCapture) -> u64 {
  let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
  let path = capture.path.as_os_str().as_encoded_bytes();
  for byte in path.iter().chain(capture.saved_at.to_le_bytes().iter()) {
    hash ^= u64::from(*byte);
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
  }
  hash
}

/// Writes the preview off the capture's path; a failure only costs the tile its picture until the
/// window makes one.
pub(super) fn write_later(store: &Path, capture: &RecentCapture, source: Source) {
  let Some(folder) = folder(store) else {
    return;
  };
  let target = file(&folder, capture);
  let spawned = std::thread::Builder::new()
    .name("recent-preview".into())
    .spawn(move || {
      if let Err(error) = write(&target, &source) {
        tracing::warn!(%error, "Cannot write a recent capture preview");
      }
    });
  if let Err(error) = spawned {
    tracing::warn!(%error, "Cannot start the recent capture preview thread");
  }
}

/// Scales the pixels to fit `SIDE` and saves them as PNG, replacing the file in one step.
pub(crate) fn write(target: &Path, source: &Source) -> Result<()> {
  let expected = u64::from(source.width) * u64::from(source.height) * 4;
  anyhow::ensure!(
    source.width > 0 && source.height > 0 && source.rgba.len() as u64 >= expected,
    "Preview pixels do not match {}x{}",
    source.width,
    source.height
  );
  let mut pixels = std::borrow::Cow::Borrowed(&source.rgba[..expected as usize]);
  if source.premultiplied {
    crate::thumbnails::unpremultiply(pixels.to_mut());
  }
  let (width, height, pixels) = if source.width.max(source.height) > SIDE {
    let scale = f64::from(SIDE) / f64::from(source.width.max(source.height));
    let width = ((f64::from(source.width) * scale).round() as u32).max(1);
    let height = ((f64::from(source.height) * scale).round() as u32).max(1);
    let small = crate::thumbnails::shrink(&pixels, (source.width, source.height), (width, height))?;
    (width, height, small)
  } else {
    (source.width, source.height, pixels.into_owned())
  };
  let image = image::RgbaImage::from_raw(width, height, pixels)
    .context("Preview pixels do not form an image")?;
  let directory = target
    .parent()
    .context("Preview path has no parent directory")?;
  std::fs::create_dir_all(directory).context("Cannot create the preview folder")?;
  let file = tempfile::NamedTempFile::new_in(directory).context("Cannot create a preview file")?;
  image
    .write_to(
      &mut std::io::BufWriter::new(file.as_file()),
      image::ImageFormat::Png,
    )
    .context("Cannot encode a preview")?;
  file.persist(target).context("Cannot replace a preview")?;
  Ok(())
}

/// Removes the previews of captures that left the list.
pub(super) fn remove(store: &Path, removed: &[RecentCapture]) {
  let Some(folder) = folder(store) else {
    return;
  };
  for capture in removed {
    let path = file(&folder, capture);
    if let Err(error) = std::fs::remove_file(&path)
      && error.kind() != std::io::ErrorKind::NotFound
    {
      tracing::debug!(%error, path = %path.display(), "Cannot remove an old preview");
    }
  }
}

/// Removes every preview but those of `kept`.
pub(super) fn prune(store: &Path, kept: &[RecentCapture]) {
  let Some(folder) = folder(store) else {
    return;
  };
  let entries = match std::fs::read_dir(&folder) {
    Ok(entries) => entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
    Err(error) => {
      tracing::warn!(%error, "Cannot read the preview folder");
      return;
    },
  };
  let keep: HashSet<PathBuf> = kept.iter().map(|capture| file(&folder, capture)).collect();
  for entry in entries.flatten() {
    let path = entry.path();
    let ours = path.extension().is_some_and(|extension| extension == "png");
    if ours
      && !keep.contains(&path)
      && let Err(error) = std::fs::remove_file(&path)
    {
      tracing::debug!(%error, path = %path.display(), "Cannot remove an old preview");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::recent_captures::CaptureKind;

  fn capture(name: &str, saved_at: i64) -> RecentCapture {
    RecentCapture {
      path: PathBuf::from(name),
      kind: CaptureKind::Screenshot,
      saved_at,
    }
  }

  #[test]
  fn each_capture_and_save_time_has_its_own_stable_file() {
    let folder = Path::new("previews");
    let first = file(folder, &capture("a.png", 1));
    assert_eq!(first, file(folder, &capture("a.png", 1)));
    assert_ne!(first, file(folder, &capture("a.png", 2)));
    assert_ne!(first, file(folder, &capture("b.png", 1)));
    // FNV-1a is fixed: previews written by an older build stay found.
    assert_eq!(key(&capture("", 0)), 0xa8c7_f832_281a_39c5);
  }

  #[test]
  fn previews_fit_the_side_keep_their_shape_and_straighten_alpha() {
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("p.png");
    let source = Source {
      rgba: Arc::new([64, 32, 16, 128].repeat(640 * 360)),
      width: 640,
      height: 360,
      premultiplied: true,
    };
    write(&target, &source).unwrap();
    let written = image::open(&target).unwrap().into_rgba8();
    assert_eq!(written.dimensions(), (SIDE, 180));
    assert_eq!(written.get_pixel(5, 5).0, [128, 64, 32, 128]);
    let small = Source {
      rgba: Arc::new(vec![255; 4 * 2 * 3]),
      width: 2,
      height: 3,
      premultiplied: false,
    };
    write(&target, &small).unwrap();
    assert_eq!(
      image::open(&target).unwrap().into_rgba8().dimensions(),
      (2, 3)
    );
  }

  #[test]
  fn mismatched_pixels_are_refused() {
    let folder = tempfile::tempdir().unwrap();
    let source = Source {
      rgba: Arc::new(vec![0; 8]),
      width: 4,
      height: 4,
      premultiplied: false,
    };
    assert!(write(&folder.path().join("p.png"), &source).is_err());
  }

  #[test]
  fn previews_of_captures_no_longer_listed_are_removed() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("recent-captures.json");
    let previews = folder(&store).unwrap();
    std::fs::create_dir_all(&previews).unwrap();
    let kept = capture("kept.png", 1);
    let gone = capture("gone.png", 2);
    for listed in [&kept, &gone] {
      std::fs::write(file(&previews, listed), b"png").unwrap();
    }
    std::fs::write(previews.join("notes.txt"), b"other").unwrap();
    prune(&store, std::slice::from_ref(&kept));
    assert!(file(&previews, &kept).is_file());
    assert!(!file(&previews, &gone).exists());
    assert!(previews.join("notes.txt").is_file());
  }
}
