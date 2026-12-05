//! Linux desktop services. File pickers go through the FileChooser portal, opening targets
//! through `xdg-open`, revealing a file through the file manager's D-Bus interface, and toasts
//! through desktop notifications.

use std::path::{Path, PathBuf};

/// Asks for a settings file to import, or where to export one (`config.json` by default).
pub async fn configuration_picker(export: bool, title: String) -> anyhow::Result<Option<PathBuf>> {
  use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
  let filter = || FileFilter::new("JSON").glob("*.json");
  let connection = crate::app::desktop_entry::portal_connection().await?;
  let request = if export {
    SelectedFiles::save_file()
      .title(title.as_str())
      .modal(true)
      .current_name("config.json")
      .filter(filter())
      .connection(Some(connection))
      .send()
      .await
  } else {
    SelectedFiles::open_file()
      .title(title.as_str())
      .modal(true)
      .multiple(false)
      .filter(filter())
      .connection(Some(connection))
      .send()
      .await
  };
  let chosen = picked(request.and_then(|request| request.response()))?;
  // The save dialog keeps whatever name was typed; a bare name gets `.json`, as on Windows.
  Ok(chosen.map(|path| match (export, path.extension()) {
    (true, None) => path.with_extension("json"),
    _ => path,
  }))
}

/// `initial` opens at its nearest existing parent, since a chosen folder may be gone.
pub async fn folder_picker(title: String, initial: PathBuf) -> anyhow::Result<Option<PathBuf>> {
  use ashpd::desktop::file_chooser::SelectedFiles;
  let connection = crate::app::desktop_entry::portal_connection().await?;
  let folder = initial.ancestors().find(|folder| folder.is_dir());
  let request = match SelectedFiles::open_file()
    .title(title.as_str())
    .modal(true)
    .directory(true)
    .multiple(false)
    .connection(Some(connection))
    .current_folder::<&Path>(folder)
  {
    Ok(request) => request.send().await,
    Err(error) => Err(error),
  };
  picked(request.and_then(|request| request.response()))
}

/// The one chosen path, or `None` when the dialog was dismissed.
fn picked(
  response: Result<ashpd::desktop::file_chooser::SelectedFiles, ashpd::Error>,
) -> anyhow::Result<Option<PathBuf>> {
  use ashpd::desktop::ResponseError;
  let files = match response {
    Ok(files) => files,
    Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
    Err(error) => return Err(anyhow::Error::new(error).context("The file chooser portal failed")),
  };
  let uri = files
    .uris()
    .first()
    .ok_or_else(|| anyhow::anyhow!("The file chooser portal returned no file"))?
    .as_str();
  crate::screenshot::platform::file_uri_to_path(uri)
    .map(Some)
    .ok_or_else(|| anyhow::anyhow!("The file chooser portal returned {uri}, not a local file"))
}

/// Opens a URL or path with the desktop's default handler.
pub async fn open_target(target: String) -> anyhow::Result<()> {
  launch_xdg_open(target)
}

/// Opens the folder holding `path` with the file selected, as Explorer does on Windows. File
/// managers without the freedesktop `FileManager1` interface open the folder only.
pub async fn reveal_in_folder(path: PathBuf) -> anyhow::Result<()> {
  match show_item(&path).await {
    Ok(()) => Ok(()),
    Err(error) => {
      tracing::debug!(error = %format!("{error:#}"), "File manager cannot select the file");
      let folder = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no containing folder", path.display()))?;
      launch_xdg_open(folder)
    },
  }
}

async fn show_item(path: &Path) -> anyhow::Result<()> {
  const FILE_MANAGER: &str = "org.freedesktop.FileManager1";
  let connection = zbus::Connection::session().await?;
  connection
    .call_method(
      Some(FILE_MANAGER),
      "/org/freedesktop/FileManager1",
      Some(FILE_MANAGER),
      "ShowItems",
      &(vec![file_uri(path)?], ""),
    )
    .await?;
  Ok(())
}

/// A `file://` URI for an absolute path, percent-encoding every byte outside the unreserved set.
pub(crate) fn file_uri(path: &Path) -> anyhow::Result<String> {
  use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
  use std::os::unix::ffi::OsStrExt;
  const KEEP: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
  anyhow::ensure!(
    path.is_absolute(),
    "{} is not an absolute path",
    path.display()
  );
  Ok(format!(
    "file://{}",
    percent_encode(path.as_os_str().as_bytes(), KEEP)
  ))
}

/// Runs on the notification fallback's blocking worker, before the notification manager exists.
pub fn show_toast(title: &str, body: &str) -> anyhow::Result<()> {
  tokio::runtime::Handle::try_current()?
    .block_on(crate::overlay::notification::show_desktop_text(title, body))
}

/// Starts `xdg-open` without waiting for the handler it launches; a separate thread reaps it so
/// no zombie process remains.
fn launch_xdg_open(target: impl AsRef<std::ffi::OsStr>) -> anyhow::Result<()> {
  use anyhow::Context;
  let mut child = std::process::Command::new("xdg-open")
    .arg(target)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .context("Start xdg-open")?;
  std::thread::Builder::new()
    .name("flinch-xdg-open".into())
    .spawn(move || match child.wait() {
      Ok(status) if !status.success() => tracing::warn!(%status, "xdg-open reported a failure"),
      Ok(_) => {},
      Err(error) => tracing::warn!(%error, "Cannot wait for xdg-open"),
    })
    .context("Start the xdg-open reaper thread")?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn file_uris_encode_reserved_bytes() {
    assert_eq!(
      file_uri(Path::new("/home/me/Pictures/Flinch 1#?%.png")).expect("absolute"),
      "file:///home/me/Pictures/Flinch%201%23%3F%25.png"
    );
    assert_eq!(
      file_uri(Path::new("/tmp/é.png")).expect("absolute"),
      "file:///tmp/%C3%A9.png"
    );
    assert!(file_uri(Path::new("relative.png")).is_err());
  }
}
