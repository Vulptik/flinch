//! Remove All Flinch Data, and setup's own per-user records.
//!
//! Removal runs in the unelevated setup window after a successful uninstall, never from the MSI.
//! It deletes only what the app creates in its settings folder (`%APPDATA%\flinch`, as
//! `src/config/paths.rs` resolves it outside speed-probe builds) and its own per-user registry
//! values. Capture folders are never touched, even one inside the settings folder.
use std::path::{Component, Path, PathBuf, Prefix};

/// Files the app writes at the top of its settings folder.
const FILES: [&str; 6] = [
  "config.json",
  "ui-state.json",
  "ui-state.json.tmp",
  "history.jsonl",
  "recent-captures.json",
  "last-region.json",
];

/// Subfolders the app owns. Only their known files are deleted; the folder goes once empty.
const FOLDERS: [&str; 3] = ["backups", "logs", "recent-previews"];

/// Whether the app wrote `name` in `folder` ("" is the settings folder itself).
fn owned(folder: &str, name: &str) -> bool {
  // Atomic saves leave `tempfile`'s `.tmp…` files behind only when interrupted.
  let leftover = name.starts_with(".tmp");
  match folder {
    "" => {
      FILES.contains(&name)
        || leftover
        || (name.starts_with("config-recovery-") && name.ends_with(".json"))
    },
    "backups" => leftover || (name.starts_with("config-") && name.ends_with(".json")),
    "logs" => name.starts_with("flinch_") && name.ends_with(".log"),
    // Small pictures of recent captures, named by a 16-digit hash.
    "recent-previews" => {
      leftover
        || name
          .strip_suffix(".png")
          .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    },
    _ => false,
  }
}

/// The capture folders a `config.json` names. They and everything inside them stay.
#[cfg(any(test, feature = "ui"))]
pub fn capture_folders(config: &[u8]) -> Vec<PathBuf> {
  let Ok(value) = serde_json::from_slice::<serde_json::Value>(config) else {
    return Vec::new();
  };
  [
    "custom_single_folder",
    "custom_screenshots_folder",
    "custom_videos_folder",
  ]
  .iter()
  .filter_map(|key| value.get(*key)?.as_str())
  .filter(|path| !path.trim().is_empty())
  .map(PathBuf::from)
  .collect()
}

/// Windows paths compare without case; `.`, separators and the `\\?\` verbatim prefix do not count.
fn parts(path: &Path) -> Vec<String> {
  path
    .components()
    .filter(|part| !matches!(part, Component::CurDir))
    .map(|part| match part {
      Component::Prefix(prefix) => match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
          format!("{}:", char::from(drive).to_ascii_lowercase())
        },
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
          r"\\{}\{}",
          server.to_string_lossy().to_lowercase(),
          share.to_string_lossy().to_lowercase()
        ),
        _ => prefix.as_os_str().to_string_lossy().to_lowercase(),
      },
      part => part.as_os_str().to_string_lossy().to_lowercase(),
    })
    .collect()
}

/// `path` is `folder` or inside it.
fn inside(path: &Path, folder: &Path) -> bool {
  let folder = parts(folder);
  !folder.is_empty() && parts(path).starts_with(&folder)
}

/// What removal did. Missing data is not a failure.
#[derive(Debug, Default)]
pub struct Removal {
  pub removed: usize,
  pub failures: Vec<String>,
}

/// Deletes the app's files under `settings`, then its folders once empty. Anything in or under
/// `captures`, links, and files the app does not write are left alone.
pub fn remove(settings: &Path, captures: &[PathBuf]) -> Removal {
  let mut removal = Removal::default();
  let protected = |path: &Path| captures.iter().any(|capture| inside(path, capture));
  for folder in FOLDERS.iter().copied().chain([""]) {
    let directory = if folder.is_empty() {
      settings.to_path_buf()
    } else {
      settings.join(folder)
    };
    // Never list through a link: a junctioned `logs` could lead anywhere, even into captures.
    match std::fs::symlink_metadata(&directory) {
      Ok(metadata) if metadata.is_dir() => {},
      Ok(_) => continue,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
      Err(error) => {
        removal
          .failures
          .push(format!("Read {}: {error}", directory.display()));
        continue;
      },
    }
    let entries = match std::fs::read_dir(&directory) {
      Ok(entries) => entries,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
      Err(error) => {
        removal
          .failures
          .push(format!("List {}: {error}", directory.display()));
        continue;
      },
    };
    for entry in entries {
      let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
          removal
            .failures
            .push(format!("List {}: {error}", directory.display()));
          continue;
        },
      };
      let name = entry.file_name();
      let Some(name) = name.to_str() else {
        continue;
      };
      if !owned(folder, name) {
        continue;
      }
      let path = entry.path();
      // Never follow a link or descend into a folder: only plain files are the app's.
      match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => {},
        Ok(_) => continue,
        Err(error) => {
          removal
            .failures
            .push(format!("Read {}: {error}", path.display()));
          continue;
        },
      }
      if protected(&path) {
        removal.failures.push(format!(
          "Kept {}: it is in a capture folder",
          path.display()
        ));
        continue;
      }
      match std::fs::remove_file(&path) {
        Ok(()) => removal.removed += 1,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
        Err(error) => removal
          .failures
          .push(format!("Delete {}: {error}", path.display())),
      }
    }
  }
  for directory in FOLDERS
    .iter()
    .map(|folder| settings.join(folder))
    .chain([settings.to_path_buf()])
  {
    remove_empty(&directory, &protected, &mut removal);
  }
  removal
}

/// Deletes the app's temporary recordings (`<temp>\Flinch\recordings`: unfinished recordings it
/// keeps for recovery), then `<temp>\Flinch` once empty. That folder is the app's alone, so it goes
/// as a whole; a link is never followed and a capture folder inside it keeps everything.
pub fn remove_temp(temp: &Path, captures: &[PathBuf]) -> Removal {
  let mut removal = Removal::default();
  let root = temp.join("Flinch");
  let recordings = root.join("recordings");
  match std::fs::symlink_metadata(&recordings) {
    Ok(metadata) if metadata.is_dir() => {
      if captures.iter().any(|capture| inside(capture, &recordings)) {
        removal.failures.push(format!(
          "Kept {}: it holds a capture folder",
          recordings.display()
        ));
      } else {
        // `remove_dir_all` removes links inside it as links, never what they point to.
        match std::fs::remove_dir_all(&recordings) {
          Ok(()) => removal.removed += 1,
          Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
          Err(error) => removal
            .failures
            .push(format!("Delete {}: {error}", recordings.display())),
        }
      }
    },
    Ok(_) => {},
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
    Err(error) => removal
      .failures
      .push(format!("Read {}: {error}", recordings.display())),
  }
  let protected = |path: &Path| captures.iter().any(|capture| inside(path, capture));
  remove_empty(&root, &protected, &mut removal);
  removal
}

/// Removes a folder only when it is empty, is not a link and is no capture folder.
fn remove_empty(directory: &Path, protected: &dyn Fn(&Path) -> bool, removal: &mut Removal) {
  match std::fs::symlink_metadata(directory) {
    Ok(metadata) if metadata.is_dir() => {},
    Ok(_) => return,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
    Err(error) => {
      removal
        .failures
        .push(format!("Read {}: {error}", directory.display()));
      return;
    },
  }
  if protected(directory) {
    return;
  }
  match std::fs::remove_dir(directory) {
    Ok(()) => removal.removed += 1,
    // Anything else in it is not the app's: keep the folder.
    Err(error)
      if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
      ) => {},
    Err(error) => removal
      .failures
      .push(format!("Delete {}: {error}", directory.display())),
  }
}

#[cfg(feature = "native-instance")]
pub mod native {
  //! The settings folder and setup's per-user registry values. Always `HKEY_CURRENT_USER`,
  //! for installs for everyone too: the setup window runs as the signed-in user.
  use windows::{
    Win32::{
      Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
      System::{
        Com::CoTaskMemFree,
        Registry::{
          HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
          RegSetKeyValueW,
        },
      },
      UI::Shell::{FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
    core::{HSTRING, PCWSTR, w},
  };

  const SETUP_KEY: PCWSTR = w!("Software\\FlinchInstaller");
  const LANGUAGE: PCWSTR = w!("Language");

  /// `%APPDATA%\flinch`, the folder `dirs::config_dir()` gives the app.
  pub fn settings_folder() -> Result<std::path::PathBuf, String> {
    // SAFETY: the shell allocates a terminated UTF-16 path; it is freed after copying.
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, None) }
      .map_err(|error| format!("Resolve the Flinch settings folder: {error}"))?;
    // SAFETY: the shell returned a live NUL-terminated string.
    let value = unsafe { path.to_string() };
    // SAFETY: this exact allocation was returned by the shell.
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    let base = value.map_err(|error| format!("Decode the Flinch settings folder: {error}"))?;
    Ok(std::path::PathBuf::from(base).join("flinch"))
  }

  fn missing(status: WIN32_ERROR) -> bool {
    status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND
  }

  /// The language an earlier setup recorded for the app, if any.
  pub fn recorded_language() -> Result<Option<String>, String> {
    let mut data = [0u16; 16];
    let mut size = std::mem::size_of_val(&data) as u32;
    // SAFETY: terminated literals; size is the byte capacity of the live buffer.
    let status = unsafe {
      RegGetValueW(
        HKEY_CURRENT_USER,
        SETUP_KEY,
        LANGUAGE,
        RRF_RT_REG_SZ,
        None,
        Some(data.as_mut_ptr().cast()),
        Some(&mut size),
      )
    };
    if missing(status) {
      return Ok(None);
    }
    if status != ERROR_SUCCESS {
      return Err(format!("Read the setup language: {}", status.0));
    }
    let length = data
      .iter()
      .position(|unit| *unit == 0)
      .unwrap_or(data.len());
    String::from_utf16(&data[..length])
      .map(Some)
      .map_err(|error| format!("Decode the setup language: {error}"))
  }

  /// Records `language` for the app, or removes a stale record when there is none to keep.
  pub fn record_language(language: Option<&str>) -> Result<(), String> {
    let Some(language) = language else {
      return delete_value(SETUP_KEY, LANGUAGE);
    };
    let text = HSTRING::from(language);
    let bytes = (text.len() + 1) * 2;
    // SAFETY: the terminated UTF-16 value lives through the call; RegSetKeyValueW creates the key.
    let status = unsafe {
      RegSetKeyValueW(
        HKEY_CURRENT_USER,
        SETUP_KEY,
        LANGUAGE,
        REG_SZ.0,
        Some(text.as_ptr().cast()),
        bytes as u32,
      )
    };
    if status != ERROR_SUCCESS {
      return Err(format!("Record the setup language: {}", status.0));
    }
    Ok(())
  }

  fn delete_value(key: PCWSTR, name: PCWSTR) -> Result<(), String> {
    // SAFETY: terminated literals; only this one value is deleted, never a key.
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, name) };
    if status == ERROR_SUCCESS || missing(status) {
      Ok(())
    } else {
      // SAFETY: both are terminated literals.
      let (key, name) = unsafe { (key.to_string(), name.to_string()) };
      Err(format!(
        "Delete {}\\{}: {}",
        key.unwrap_or_default(),
        name.unwrap_or_default(),
        status.0
      ))
    }
  }

  /// The app's per-user registry values: its sign-in start entry, the entry's approval state,
  /// and the language setup recorded. Keys stay; Windows and setup own them.
  pub fn remove_values() -> Vec<String> {
    [
      (
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
        w!("flinch"),
      ),
      (
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run"),
        w!("flinch"),
      ),
      (SETUP_KEY, LANGUAGE),
    ]
    .into_iter()
    .filter_map(|(key, name)| delete_value(key, name).err())
    .collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  struct Scratch(PathBuf);
  impl Scratch {
    fn new(name: &str) -> Self {
      let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
      let path = std::env::temp_dir().join(format!(
        "flinch-installer-data-{name}-{}-{nanos}",
        std::process::id()
      ));
      std::fs::create_dir_all(&path).expect("scratch folder");
      Self(path)
    }
    fn file(&self, relative: &str) -> PathBuf {
      let path = self.0.join(relative);
      std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
      std::fs::write(&path, b"data").expect("file");
      path
    }
  }
  impl Drop for Scratch {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn removes_the_app_files_and_keeps_everything_else() {
    let scratch = Scratch::new("owned");
    let settings = scratch.0.join("flinch");
    let app = [
      "flinch/config.json",
      "flinch/ui-state.json",
      "flinch/ui-state.json.tmp",
      "flinch/history.jsonl",
      "flinch/recent-captures.json",
      "flinch/last-region.json",
      "flinch/config-recovery-a1B2c3.json",
      "flinch/.tmpQx81Zp",
      "flinch/backups/config-1.2.1.json",
      "flinch/backups/.tmp0aZ9yX",
      "flinch/logs/flinch_2026-11-30.log",
      "flinch/logs/flinch_frontend_2026-11-30.log",
      "flinch/recent-previews/a8c7f832281a39c5.png",
      "flinch/recent-previews/.tmpK2m4Lp",
    ]
    .map(|path| scratch.file(path));
    let other = [
      "flinch/notes.txt",
      "flinch/logs/crash.dmp",
      "flinch/recent-previews/holiday.png",
      "flinch/plugins/thing.json",
      "elsewhere/config.json",
    ]
    .map(|path| scratch.file(path));
    let removal = remove(&settings, &[]);
    assert!(removal.failures.is_empty(), "{:?}", removal.failures);
    assert!(app.iter().all(|path| !path.exists()));
    assert!(other.iter().all(|path| path.exists()));
    assert!(
      !settings.join("backups").exists(),
      "an emptied app folder goes"
    );
    assert!(
      settings.join("logs").exists(),
      "a folder with other files stays"
    );
    assert!(settings.exists());
  }

  #[test]
  fn an_emptied_settings_folder_goes_and_missing_data_is_no_failure() {
    let scratch = Scratch::new("empty");
    let settings = scratch.0.join("flinch");
    scratch.file("flinch/config.json");
    scratch.file("flinch/logs/flinch_x.log");
    let removal = remove(&settings, &[]);
    assert!(removal.failures.is_empty(), "{:?}", removal.failures);
    assert!(!settings.exists());
    let again = remove(&settings, &[]);
    assert!(again.failures.is_empty() && again.removed == 0);
  }

  #[test]
  fn capture_folders_are_never_touched_even_inside_the_settings_folder() {
    let scratch = Scratch::new("captures");
    let settings = scratch.0.join("flinch");
    let config = format!(
      r#"{{"custom_screenshots_folder": {:?}, "custom_videos_folder": {:?}, "custom_single_folder": {:?}}}"#,
      settings.join("Shots").to_string_lossy(),
      settings.join("LOGS").to_string_lossy(),
      settings.join("Empty Captures").to_string_lossy(),
    );
    std::fs::create_dir_all(&settings).expect("settings");
    std::fs::write(settings.join("config.json"), &config).expect("config");
    let captures = capture_folders(config.as_bytes());
    assert_eq!(captures.len(), 3);
    // A capture folder named like the app's files or folders, an app-named file inside one,
    // and an empty capture folder.
    let kept = [
      "flinch/Shots/config.json",
      "flinch/Shots/Screenshot 2026-11-30.png",
      "flinch/Shots/backups/config-1.2.1.json",
      "flinch/logs/flinch_capture.log",
      "flinch/logs/clip.mp4",
    ]
    .map(|path| scratch.file(path));
    std::fs::create_dir_all(settings.join("Empty Captures")).expect("empty capture folder");
    let removal = remove(&settings, &captures);
    assert!(kept.iter().all(|path| path.exists()));
    assert!(
      settings.join("Empty Captures").is_dir(),
      "an empty capture folder stays"
    );
    assert!(
      !settings.join("config.json").exists(),
      "the app's own file still goes"
    );
    assert_eq!(removal.failures.len(), 1, "{:?}", removal.failures);
    assert!(removal.failures[0].contains("capture folder"));
  }

  #[test]
  fn a_capture_folder_that_is_the_settings_folder_keeps_everything() {
    let scratch = Scratch::new("same");
    let settings = scratch.0.join("flinch");
    let config = scratch.file("flinch/config.json");
    let log = scratch.file("flinch/logs/flinch_x.log");
    let removal = remove(&settings, &[scratch.0.join("FLINCH").join(".")]);
    assert!(config.exists() && log.exists());
    assert_eq!(removal.removed, 0);
    assert_eq!(removal.failures.len(), 2);
  }

  #[test]
  fn a_linked_app_folder_is_never_listed() {
    let scratch = Scratch::new("junction");
    let settings = scratch.0.join("flinch");
    let target = scratch.file("elsewhere/flinch_notes.log");
    scratch.file("flinch/config.json");
    // A junction needs no privilege, unlike a directory symlink.
    let made = std::process::Command::new("cmd")
      .args(["/C", "mklink", "/J"])
      .arg(settings.join("logs"))
      .arg(scratch.0.join("elsewhere"))
      .output()
      .is_ok_and(|output| output.status.success());
    assert!(made, "create the junction");
    let removal = remove(&settings, &[]);
    assert!(target.exists(), "files behind a junctioned folder stay");
    assert!(!settings.join("config.json").exists());
    assert!(removal.failures.is_empty(), "{:?}", removal.failures);
  }

  #[test]
  fn temporary_recordings_go_and_a_capture_folder_inside_keeps_them() {
    let scratch = Scratch::new("temp");
    let recording = scratch.file("Flinch/recordings/video-2026-10-24/part.mp4");
    let removal = remove_temp(&scratch.0, &[]);
    assert!(removal.failures.is_empty(), "{:?}", removal.failures);
    assert!(!recording.exists());
    assert!(
      !scratch.0.join("Flinch").exists(),
      "the emptied app folder goes"
    );
    assert!(
      remove_temp(&scratch.0, &[]).failures.is_empty(),
      "missing data is no failure"
    );

    let kept = scratch.file("Flinch/recordings/Clips/clip.mp4");
    let capture = scratch.0.join("Flinch").join("recordings").join("Clips");
    let removal = remove_temp(&scratch.0, &[capture]);
    assert!(kept.exists());
    assert_eq!(removal.failures.len(), 1, "{:?}", removal.failures);
  }

  #[test]
  fn linked_temporary_recordings_are_never_followed() {
    let scratch = Scratch::new("temp-junction");
    let target = scratch.file("elsewhere/keep.mp4");
    std::fs::create_dir_all(scratch.0.join("Flinch")).expect("app folder");
    let made = std::process::Command::new("cmd")
      .args(["/C", "mklink", "/J"])
      .arg(scratch.0.join("Flinch").join("recordings"))
      .arg(scratch.0.join("elsewhere"))
      .output()
      .is_ok_and(|output| output.status.success());
    assert!(made, "create the junction");
    remove_temp(&scratch.0, &[]);
    assert!(target.exists(), "files behind a junction stay");
  }

  #[test]
  fn capture_folders_match_however_windows_spells_them() {
    let file = Path::new(r"C:\Users\Me\AppData\Roaming\flinch\Shots\config.json");
    for spelling in [
      r"\\?\C:\Users\Me\AppData\Roaming\flinch\Shots",
      "c:/users/me/appdata/roaming/flinch/shots/",
      r"C:\Users\Me\.\AppData\Roaming\FLINCH\Shots",
    ] {
      assert!(inside(file, Path::new(spelling)), "{spelling}");
    }
    assert!(inside(
      Path::new(r"\\?\UNC\Server\Share\Clips\a.log"),
      Path::new(r"\\server\share\clips")
    ));
    assert!(!inside(
      Path::new(r"C:\Users\Me\ShotsMore\a.json"),
      Path::new(r"C:\Users\Me\Shots")
    ));
    assert!(!inside(
      Path::new(r"D:\Shots\a.json"),
      Path::new(r"C:\Shots")
    ));
  }

  #[test]
  fn capture_folders_come_only_from_named_non_empty_settings() {
    assert!(capture_folders(b"not json").is_empty());
    assert!(
      capture_folders(br#"{"custom_videos_folder": "  ", "custom_single_folder": null}"#)
        .is_empty()
    );
    assert_eq!(
      capture_folders(br#"{"custom_videos_folder": "D:\\Clips", "other_folder": "E:\\X"}"#),
      [PathBuf::from("D:\\Clips")]
    );
  }
}
