//! Flinch's identity on the Linux desktop. Windows are tagged with the app id, and the desktop
//! entry of the same name gives the dock, the app grid and the portals Flinch's name and icon. A
//! package installs that entry system-wide; an unpackaged build writes its own into the user's
//! data directory, pointing at the running executable.

use std::path::{Path, PathBuf};

use anyhow::Context;

pub(crate) const APP_ID: &str = "dev.vulptik.Flinch";
const ICON: &[u8] = include_bytes!("../../icons/Square44x44Logo.targetsize-256.png");

/// Whether Flinch runs inside Flatpak, whose sandbox marks itself with this file.
pub(crate) fn sandboxed() -> bool {
  Path::new("/.flatpak-info").is_file()
}

/// A session bus connection for one portal conversation. Outside Flatpak the portal cannot tell
/// which app is asking, so it files permissions such as screenshot access under one empty id that
/// every host app shares; registering the connection as `APP_ID` gives Flinch its own, the same
/// one the Flatpak has. The registration belongs to the connection and must come before its
/// first portal call. A portal without the registry (before 1.19) still answers, under the
/// shared id.
pub(crate) async fn portal_connection() -> ashpd::Result<ashpd::zbus::Connection> {
  static UNSUPPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
  let connection = ashpd::zbus::Connection::session().await?;
  if sandboxed() || UNSUPPORTED.load(std::sync::atomic::Ordering::Acquire) {
    return Ok(connection);
  }
  let registered = match ashpd::AppID::try_from(APP_ID) {
    Ok(id) => ashpd::register_host_app_with_connection(connection.clone(), id).await,
    Err(error) => Err(error),
  };
  if let Err(error) = registered {
    UNSUPPORTED.store(true, std::sync::atomic::Ordering::Release);
    tracing::info!(%error, "The portal keeps no identity for Flinch; using the shared host id");
  }
  Ok(connection)
}

/// How this copy was installed, as Settings names it: `flatpak`, `package` (a native package's
/// entry in the system data directories) or empty for an unpackaged build, which hides the
/// Installation row. Only native packages check for updates; Flatpak updates itself.
pub(crate) fn channel() -> &'static str {
  channel_with(sandboxed(), &system_data_dirs())
}

/// `channel` for a given sandbox state and data directories. Flatpak exports its apps' entries
/// into data directories of their own, which most distributions list in `XDG_DATA_DIRS`; an entry
/// there belongs to the Flatpak copy, not to this executable, so it does not make this a package.
fn channel_with(sandboxed: bool, dirs: &[PathBuf]) -> &'static str {
  if sandboxed {
    return "flatpak";
  }
  let native: Vec<PathBuf> = dirs
    .iter()
    .filter(|dir| !flatpak_exports(dir))
    .cloned()
    .collect();
  if packaged_entry(&native).is_some() {
    "package"
  } else {
    ""
  }
}

/// Whether a data directory lies inside a Flatpak exports tree, such as
/// `/var/lib/flatpak/exports/share` or `~/.local/share/flatpak/exports/share`.
fn flatpak_exports(dir: &Path) -> bool {
  let parts: Vec<_> = dir.components().map(|part| part.as_os_str()).collect();
  parts
    .windows(2)
    .any(|pair| pair[0] == "flatpak" && pair[1] == "exports")
}

/// Tags every later window with the app id and makes sure a desktop entry carries it. Runs once
/// the Slint backend is chosen, before any window opens. Failures only cost the dock name and
/// icon, so they are logged and startup goes on.
pub(crate) fn register() {
  if let Err(error) = flinch_settings::slint::set_xdg_app_id(APP_ID) {
    tracing::warn!(%error, "Windows will not carry the Flinch app id");
  }
  if packaged_entry(&system_data_dirs()).is_some() {
    return;
  }
  if let Err(error) = install_user_entry() {
    tracing::warn!(error = %format!("{error:#}"), "Cannot write the Flinch desktop entry");
  }
}

/// The data directories a package installs into, per the XDG Base Directory specification.
fn system_data_dirs() -> Vec<PathBuf> {
  let value = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
  let value = if value.is_empty() {
    "/usr/local/share:/usr/share"
  } else {
    value.as_str()
  };
  value
    .split(':')
    .filter(|dir| Path::new(dir).is_absolute())
    .map(PathBuf::from)
    .collect()
}

fn packaged_entry(dirs: &[PathBuf]) -> Option<PathBuf> {
  dirs
    .iter()
    .map(|dir| dir.join("applications").join(format!("{APP_ID}.desktop")))
    .find(|entry| entry.is_file())
}

fn install_user_entry() -> anyhow::Result<()> {
  let data = dirs::data_dir().context("No user data directory")?;
  let executable = std::env::current_exe().context("Locate the Flinch executable")?;
  let entry = desktop_entry(&crate::autostart::desktop_exec(&executable)?);
  write_if_changed(
    &data
      .join("icons/hicolor/256x256/apps")
      .join(format!("{APP_ID}.png")),
    ICON,
  )?;
  write_if_changed(
    &data.join("applications").join(format!("{APP_ID}.desktop")),
    entry.as_bytes(),
  )
}

/// Languages whose tray labels name the desktop actions, beside the English default.
const TRANSLATED: [&str; 4] = ["fr", "de", "es", "it"];

/// Flinch starts in the tray with no window, so no startup notification is promised: the shell
/// would spin until it gave up. Launching it again while it runs opens settings. The actions are
/// the dock's and app grid's right-click menu, the tray's main items for desktops without one.
/// KDE Plasma's KWin lets the executable this entry runs take screenshots without the portal.
fn desktop_entry(exec: &str) -> String {
  use std::fmt::Write;
  let actions = super::instance::ACTIONS;
  let mut entry = format!(
    "[Desktop Entry]\n\
     Type=Application\n\
     Name=Flinch\n\
     Comment=Take screenshots and record your screen\n\
     Exec={exec}\n\
     Icon={APP_ID}\n\
     Terminal=false\n\
     Categories=Utility;\n\
     Keywords=screenshot;screen;capture;recording;video;gif;\n\
     StartupNotify=false\n\
     StartupWMClass={APP_ID}\n\
     Actions={};\n\
     X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n",
    actions.join(";")
  );
  for action in actions {
    let _ = write!(
      entry,
      "\n[Desktop Action {action}]\nName={}\n",
      action_name("en", action)
    );
    for language in TRANSLATED {
      let _ = writeln!(entry, "Name[{language}]={}", action_name(language, action));
    }
    let _ = writeln!(entry, "Exec={exec} --action {action}");
  }
  entry
}

/// The tray's own label for an action, so both menus read alike.
fn action_name(language: &str, action: &str) -> &'static str {
  let labels = crate::i18n::tray(language);
  match action {
    "screenshot" => labels.screenshot,
    "capture-edit" => labels.capture_edit,
    "recent-window" => labels.recent,
    "quit" => labels.quit,
    _ => labels.settings,
  }
}

/// Rewriting an unchanged file would wake every watcher of the directory on each launch.
fn write_if_changed(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
  if std::fs::read(path).is_ok_and(|existing| existing == contents) {
    return Ok(());
  }
  if let Some(parent) = path.parent() {
    std::fs::create_dir_all(parent).with_context(|| format!("Create {}", parent.display()))?;
  }
  std::fs::write(path, contents).with_context(|| format!("Write {}", path.display()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_entry_names_flinch_and_its_icon() {
    let entry = desktop_entry(r#""/opt/flinch/flinch""#);
    assert!(entry.starts_with("[Desktop Entry]\n"));
    assert!(entry.contains("\nExec=\"/opt/flinch/flinch\"\n"));
    assert!(entry.contains(&format!("\nIcon={APP_ID}\n")));
    assert!(entry.contains(&format!("\nStartupWMClass={APP_ID}\n")));
    assert!(entry.contains("\nStartupNotify=false\n"));
    assert!(entry.contains("\nActions=screenshot;capture-edit;recent-window;settings;quit;\n"));
    assert!(entry.contains("\n[Desktop Action quit]\nName=Exit\n"));
    assert!(entry.contains("\n[Desktop Action recent-window]\nName=Recent Captures\n"));
    assert!(entry.contains("\n[Desktop Action capture-edit]\nName=Capture and Edit\n"));
    assert!(entry.contains("\nExec=\"/opt/flinch/flinch\" --action capture-edit\n"));
    assert!(entry.contains("\nName[de]="));
  }

  /// Packages install this file; it is the entry an unpackaged build writes, run from `PATH`.
  #[test]
  fn the_packaged_entry_is_the_generated_one() {
    assert_eq!(
      include_str!("../../packaging/linux/dev.vulptik.Flinch.desktop"),
      desktop_entry("flinch")
    );
  }

  #[test]
  fn a_packaged_entry_is_found_in_any_data_dir() {
    let first = tempfile::tempdir().expect("temp dir");
    let second = tempfile::tempdir().expect("temp dir");
    let dirs = [first.path().to_path_buf(), second.path().to_path_buf()];
    assert_eq!(packaged_entry(&dirs), None);
    let applications = second.path().join("applications");
    std::fs::create_dir_all(&applications).expect("applications dir");
    let entry = applications.join(format!("{APP_ID}.desktop"));
    std::fs::write(&entry, "[Desktop Entry]\n").expect("entry");
    assert_eq!(packaged_entry(&dirs), Some(entry));
  }

  fn write_entry(data_dir: &Path) {
    let applications = data_dir.join("applications");
    std::fs::create_dir_all(&applications).expect("applications dir");
    std::fs::write(
      applications.join(format!("{APP_ID}.desktop")),
      "[Desktop Entry]\n",
    )
    .expect("entry");
  }

  #[test]
  fn a_flatpak_export_is_not_a_native_package() {
    let root = tempfile::tempdir().expect("temp dir");
    let system = root.path().join("var/lib/flatpak/exports/share");
    let user = root.path().join("home/.local/share/flatpak/exports/share");
    write_entry(&system);
    write_entry(&user);
    assert_eq!(channel_with(false, &[system.clone(), user.clone()]), "");
    let usr = root.path().join("usr/share");
    write_entry(&usr);
    assert_eq!(channel_with(false, &[system, usr.clone(), user]), "package");
    assert_eq!(channel_with(true, &[usr]), "flatpak");
    assert_eq!(channel_with(false, &[]), "");
  }

  #[test]
  fn unchanged_files_are_left_alone() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("nested/entry.desktop");
    write_if_changed(&path, b"one").expect("first write");
    let written = std::fs::metadata(&path)
      .and_then(|meta| meta.modified())
      .expect("mtime");
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_if_changed(&path, b"one").expect("same contents");
    assert_eq!(
      std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .expect("mtime"),
      written
    );
    write_if_changed(&path, b"two").expect("new contents");
    assert_eq!(std::fs::read(&path).expect("read"), b"two");
  }

  #[test]
  fn the_icon_is_a_png() {
    assert!(ICON.starts_with(b"\x89PNG\r\n\x1a\n"));
  }
}
