//! Deleting a capture from History: the file goes to the Recycle Bin (Windows) or the desktop's
//! trash (Linux), so a mistake can be undone there, never straight off the disk.

use std::path::PathBuf;

/// Moves the file to the Recycle Bin. A file Windows cannot recycle (a network share, a drive
/// without a Recycle Bin) is not deleted silently: Windows asks first.
#[cfg(windows)]
pub async fn move_to_trash(path: PathBuf) -> Result<(), String> {
  tokio::task::spawn_blocking(move || recycle(&path))
    .await
    .map_err(|error| format!("Recycle task failed: {error}"))?
}

#[cfg(windows)]
fn recycle(path: &std::path::Path) -> Result<(), String> {
  use std::os::windows::ffi::OsStrExt;
  use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    SHFILEOPSTRUCTW, SHFileOperationW,
  };
  use windows::core::PCWSTR;
  // The list of paths ends with two nulls.
  let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
  from.extend([0, 0]);
  let flags = FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING;
  let mut operation = SHFILEOPSTRUCTW {
    wFunc: FO_DELETE,
    pFrom: PCWSTR(from.as_ptr()),
    fFlags: u16::try_from(flags.0).map_err(|error| error.to_string())?,
    ..Default::default()
  };
  // SAFETY: `operation` and the path buffer it points to outlive the call.
  let code = unsafe { SHFileOperationW(&mut operation) };
  if code != 0 {
    return Err(format!(
      "Recycling {} failed with code {code:#x}",
      path.display()
    ));
  }
  if operation.fAnyOperationsAborted.as_bool() {
    return Err(format!("Recycling {} was cancelled", path.display()));
  }
  Ok(())
}

/// Moves the file to the trash through the desktop's Trash portal, which works inside Flatpak.
#[cfg(target_os = "linux")]
pub async fn move_to_trash(path: PathBuf) -> Result<(), String> {
  let file = std::fs::File::open(&path)
    .map_err(|error| format!("Cannot open {}: {error}", path.display()))?;
  ashpd::desktop::trash::trash_file(&file)
    .await
    .map_err(|error| format!("Cannot move {} to the trash: {error}", path.display()))
}

/// Moves the file to the Trash as Finder does, so Put Back can restore it.
#[cfg(target_os = "macos")]
pub async fn move_to_trash(path: PathBuf) -> Result<(), String> {
  tokio::task::spawn_blocking(move || trash(&path))
    .await
    .map_err(|error| format!("Trash task failed: {error}"))?
}

#[cfg(target_os = "macos")]
fn trash(path: &std::path::Path) -> Result<(), String> {
  use objc2_foundation::{NSFileManager, NSString, NSURL};
  let text = path
    .to_str()
    .ok_or_else(|| format!("{} is not a valid Unicode path", path.display()))?;
  let url = NSURL::fileURLWithPath(&NSString::from_str(text));
  NSFileManager::defaultManager()
    .trashItemAtURL_resultingItemURL_error(&url, None)
    .map_err(|error| {
      format!(
        "Cannot move {} to the Trash: {}",
        path.display(),
        error.localizedDescription()
      )
    })
}
