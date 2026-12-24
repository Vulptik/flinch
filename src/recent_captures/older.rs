//! Captures in the save folders that History does not list: saved before it kept everything, or
//! dropped by the earlier limit. Only names a Flinch template wrote count.

use super::presence::Drives;
use super::{CaptureKind, RecentCapture, store};
use crate::filename::matching::Pattern;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Subfolder templates rarely go deeper than year, month and day.
const DEPTH: usize = 6;
/// Files and folders looked at before giving up on a save folder that is really a whole drive.
const LOOKED_AT: usize = 300_000;
/// The default in early versions.
const EARLIER_TEMPLATE: &str = "%APP%_%TYPE%_%DATETIME%";

#[derive(Debug, Default)]
pub struct Found {
  pub captures: Vec<RecentCapture>,
  /// Every folder could be read to the end, so finding nothing means there is nothing.
  pub complete: bool,
}

pub fn patterns(current: &str) -> Vec<Pattern> {
  let mut templates = vec![crate::filename::DEFAULT_TEMPLATE, EARLIER_TEMPLATE];
  if !templates.contains(&current) {
    templates.push(current);
  }
  templates.into_iter().filter_map(Pattern::new).collect()
}

/// Looks through the save folders; `stop` ends it early.
pub fn find(
  roots: &[PathBuf],
  listed: &[RecentCapture],
  patterns: &[Pattern],
  stop: impl Fn() -> bool,
) -> Found {
  let mut seen: HashSet<PathBuf> = listed
    .iter()
    .map(|capture| store::identity(&capture.path))
    .collect();
  let mut found = Found {
    captures: Vec::new(),
    complete: true,
  };
  let mut drives = Drives::default();
  let mut looked_at = 0usize;
  let mut folders: Vec<(PathBuf, usize)> = roots.iter().map(|root| (root.clone(), 0)).collect();
  while let Some((folder, depth)) = folders.pop() {
    let entries = match std::fs::read_dir(&folder) {
      Ok(entries) => entries,
      // Nothing was ever saved there, unless its drive is missing.
      Err(error)
        if error.kind() == std::io::ErrorKind::NotFound && drives.is_connected(&folder) =>
      {
        continue;
      },
      Err(error) => {
        tracing::warn!(%error, folder = %folder.display(), "Cannot look for older captures");
        found.complete = false;
        continue;
      },
    };
    for entry in entries {
      looked_at += 1;
      if stop() || looked_at > LOOKED_AT {
        tracing::info!(looked_at, "Stopped looking for older captures");
        found.complete = false;
        return found;
      }
      // Links are neither files nor folders here, so nothing leads out of the save folders.
      let (entry, kind) = match entry.and_then(|entry| entry.file_type().map(|kind| (entry, kind)))
      {
        Ok(read) => read,
        Err(error) => {
          tracing::debug!(%error, folder = %folder.display(), "Skipped a file");
          continue;
        },
      };
      let path = entry.path();
      if kind.is_dir() {
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if depth < DEPTH && !hidden {
          folders.push((path, depth + 1));
        }
      } else if kind.is_file()
        && let Some(capture) = capture(&path, patterns, || {
          entry.metadata().and_then(|metadata| metadata.modified())
        })
        && seen.insert(store::identity(&path))
      {
        found.captures.push(capture);
      }
    }
  }
  found
}

fn capture(
  path: &Path,
  patterns: &[Pattern],
  modified: impl Fn() -> std::io::Result<std::time::SystemTime>,
) -> Option<RecentCapture> {
  let extension = path.extension()?.to_str()?.to_ascii_lowercase();
  let (kind, name) = match extension.as_str() {
    "png" | "jpg" | "jpeg" | "webp" => (CaptureKind::Screenshot, "screenshot"),
    "mp4" => (CaptureKind::Recording, "recording"),
    "gif" => (CaptureKind::Gif, "gif"),
    _ => return None,
  };
  let stem = path.file_stem()?.to_str()?;
  let named = patterns
    .iter()
    .filter_map(|pattern| pattern.read(stem))
    .find(|named| named.capture_type.is_none_or(|named| named == name))?;
  let saved_at = match named.taken {
    Some(taken) => taken,
    None => chrono::DateTime::<chrono::Utc>::from(modified().ok()?).timestamp(),
  };
  Some(RecentCapture {
    path: path.to_path_buf(),
    kind,
    saved_at,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn write(folder: &Path, names: &[&str]) {
    std::fs::create_dir_all(folder).unwrap();
    for name in names {
      std::fs::write(folder.join(name), b"x").unwrap();
    }
  }

  #[test]
  fn only_flinch_s_own_unlisted_captures_are_found() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("Flinch");
    write(
      &root,
      &[
        "2026-11-08_14-32-05-123_Discord_screenshot.png",
        "2026-11-08_14-32-05-123_Discord_screenshot (1).JPG",
        "2026-11-09_10-00-00-000_recording.mp4",
        "holiday.png",
        "2026-11-08_14-32-05-123_Discord_screenshot.txt",
        "2026-11-08_14-32-05-123_Discord_recording.png",
      ],
    );
    write(
      &root.join("2026-10"),
      &[
        "chrome_gif_2026-10-01_08-00-00-000.gif",
        "2026-10-02_08-00-00-000_a_screenshot.webp",
      ],
    );
    write(
      &root.join(".hidden"),
      &["2026-10-02_08-00-00-000_a_screenshot.png"],
    );
    let listed = [RecentCapture {
      path: root.join("2026-11-09_10-00-00-000_recording.mp4"),
      kind: CaptureKind::Recording,
      saved_at: 1,
    }];
    let patterns = patterns("fixed");
    // The same folder twice, as two settings may name it, and one never made.
    let roots = [root.clone(), root.join("2026-10"), folder.path().join("no")];
    let found = find(&roots, &listed, &patterns, || false);
    let mut names: Vec<_> = found
      .captures
      .iter()
      .map(|capture| {
        (
          capture
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
          capture.kind,
        )
      })
      .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
      names,
      [
        (
          "2026-10-02_08-00-00-000_a_screenshot.webp".to_owned(),
          CaptureKind::Screenshot
        ),
        (
          "2026-11-08_14-32-05-123_Discord_screenshot (1).JPG".into(),
          CaptureKind::Screenshot
        ),
        (
          "2026-11-08_14-32-05-123_Discord_screenshot.png".into(),
          CaptureKind::Screenshot
        ),
        (
          "chrome_gif_2026-10-01_08-00-00-000.gif".into(),
          CaptureKind::Gif
        ),
      ]
    );
    assert!(found.complete);
    assert!(!find(&roots, &listed, &patterns, || true).complete);
  }

  #[test]
  fn a_name_without_a_time_takes_the_file_s() {
    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), &["2020-01-02 screenshot.png"]);
    let found = find(
      &[folder.path().to_path_buf()],
      &[],
      &patterns("%DATE% %TYPE%"),
      || false,
    );
    let saved = found.captures[0].saved_at;
    assert!((chrono::Utc::now().timestamp() - saved).abs() < 60);
  }

  #[test]
  fn a_folder_that_cannot_be_read_leaves_the_search_unfinished() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(!find(&[file], &[], &patterns("fixed"), || false).complete);
  }
}
