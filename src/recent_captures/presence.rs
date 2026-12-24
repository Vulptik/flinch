//! Where a listed capture's file is now. A drive or network folder that is not connected says
//! nothing about the captures on it, so they stay in History until it comes back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
  Here,
  /// Its drive is not connected, or cannot be read now.
  Away,
  /// Its whole folder is missing or empty: renamed, moved, or a drive Flinch cannot tell from a
  /// plain folder. Not shown, but remembered in case it returns.
  Moved,
  /// Deleted, moved or renamed: the rest of its folder is still there.
  Gone,
}

/// Looks captures up, asking about each drive once: one that does not answer can take many
/// seconds, and would again for every capture on it.
#[derive(Default)]
pub struct Drives(HashMap<PathBuf, bool>);

impl Drives {
  pub fn presence(&mut self, path: &Path) -> Presence {
    if !self.is_connected(path) {
      return Presence::Away;
    }
    match std::fs::metadata(path) {
      Ok(metadata) if metadata.is_file() => Presence::Here,
      Ok(_) => Presence::Gone,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        if path.parent().is_some_and(holds_anything) {
          Presence::Gone
        } else {
          Presence::Moved
        }
      },
      Err(error) => {
        tracing::debug!(%error, path = %path.display(), "Cannot look at a capture now");
        Presence::Away
      },
    }
  }

  pub fn is_connected(&mut self, path: &Path) -> bool {
    match drive(path) {
      Some(drive) => *self
        .0
        .entry(drive)
        .or_insert_with_key(|drive| holds_anything(drive)),
      None => true,
    }
  }
}

fn holds_anything(folder: &Path) -> bool {
  std::fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_some())
}

/// `D:\` or `\\server\share\`.
#[cfg(windows)]
fn drive(path: &Path) -> Option<PathBuf> {
  use std::path::Component;
  let mut parts = path.components();
  match (parts.next()?, parts.next()?) {
    (prefix @ Component::Prefix(_), root @ Component::RootDir) => {
      Some([prefix, root].iter().collect())
    },
    _ => None,
  }
}

/// The folder a removable or network drive appears in, by the usual places. Unmounting leaves it
/// empty or takes it away.
#[cfg(not(windows))]
fn drive(path: &Path) -> Option<PathBuf> {
  let depth = [
    ("/run/media", 5),
    ("/media", 4),
    ("/mnt", 3),
    ("/Volumes", 3),
  ]
  .into_iter()
  .find_map(|(place, depth)| path.starts_with(place).then_some(depth))?;
  (path.components().count() > depth).then(|| path.components().take(depth).collect())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_deleted_capture_is_told_from_a_missing_folder() {
    let folder = tempfile::tempdir().unwrap();
    let shots = folder.path().join("shots");
    std::fs::create_dir(&shots).unwrap();
    let kept = shots.join("kept.png");
    std::fs::write(&kept, b"png").unwrap();
    let mut drives = Drives::default();
    assert_eq!(drives.presence(&kept), Presence::Here);
    assert_eq!(drives.presence(&shots.join("gone.png")), Presence::Gone);
    assert_eq!(drives.presence(&shots), Presence::Gone, "not a file");
    assert_eq!(
      drives.presence(&folder.path().join("renamed").join("a.png")),
      Presence::Moved
    );
    std::fs::remove_file(&kept).unwrap();
    assert_eq!(
      drives.presence(&kept),
      Presence::Moved,
      "an empty folder may be a drive that is not mounted"
    );
  }

  #[test]
  fn captures_on_an_unplugged_drive_are_away() {
    #[cfg(windows)]
    let (path, root) = {
      let free = ('D'..='Z')
        .map(|letter| format!(r"{letter}:\"))
        .find(|root| !Path::new(root).exists())
        .expect("a free drive letter");
      (Path::new(&free).join("Flinch").join("a.png"), free)
    };
    #[cfg(not(windows))]
    let (path, root) = (
      PathBuf::from("/run/media/nobody/flinch-test/Flinch/a.png"),
      "/run/media/nobody/flinch-test",
    );
    assert_eq!(drive(&path), Some(PathBuf::from(root)));
    let mut drives = Drives::default();
    assert_eq!(drives.presence(&path), Presence::Away);
    assert_eq!(drives.0.len(), 1);
    assert_eq!(drive(Path::new("a.png")), None);
  }

  #[cfg(windows)]
  #[test]
  fn a_network_share_is_a_drive_of_its_own() {
    assert_eq!(
      drive(Path::new(r"\\nas\captures\2026-12\a.png")),
      Some(PathBuf::from(r"\\nas\captures\"))
    );
  }

  #[cfg(not(windows))]
  #[test]
  fn mounted_drives_are_found_by_their_usual_places() {
    let of = |path: &str| drive(Path::new(path)).map(|drive| drive.display().to_string());
    assert_eq!(of("/mnt/nas/a.png").as_deref(), Some("/mnt/nas"));
    assert_eq!(
      of("/media/me/USB/Flinch/a.png").as_deref(),
      Some("/media/me/USB")
    );
    assert_eq!(of("/Volumes/USB/a.png").as_deref(), Some("/Volumes/USB"));
    assert_eq!(of("/home/me/Pictures/a.png"), None);
    assert_eq!(of("/mnt/a.png"), None);
  }
}
