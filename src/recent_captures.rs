//! Every saved capture: the newest few in the tray menu, all of them in the History window, to open,
//! copy, pin or show in their folder. Kept in `history.jsonl` beside the settings (see `store`) until
//! the capture is deleted. One on a drive that is not connected stays listed; see `presence`.

use crate::app::context::AppHandle;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod older;
mod presence;
pub(crate) mod previews;
mod store;
mod trash;

pub use presence::Presence;

/// How many of the newest captures keep their preview on disk, about 50 MB. Older ones get theirs from
/// the capture when they come into view.
const PREVIEWS: usize = 1000;
/// How many captures the tray menu lists.
pub const MENU: usize = 5;
/// How many of the newest captures the menu considers to find that many still on disk.
const MENU_REACH: usize = 50;
/// The shortest time between two looks at which captures were deleted.
const TIDY_EVERY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
  Screenshot,
  Recording,
  Gif,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentCapture {
  pub path: PathBuf,
  pub kind: CaptureKind,
  /// Unix seconds when it was saved.
  pub saved_at: i64,
}

/// Serializes read-modify-write: screenshots, recordings and GIFs can finish at the same time.
static STORE: Mutex<()> = Mutex::new(());

/// Beside the settings file. Tests use their isolated settings path, or keep no list at all.
fn store_path(app: &AppHandle) -> Result<Option<PathBuf>> {
  #[cfg(test)]
  let settings = match app.test_config_path() {
    Some(path) => path,
    None => return Ok(None),
  };
  #[cfg(not(test))]
  let settings = {
    let _ = app;
    crate::config::Config::config_file().context("Failed to get config file path")?
  };
  Ok(Some(
    settings
      .parent()
      .context("Configuration path has no parent directory")?
      .join(store::FILE),
  ))
}

/// Runs `work` on the history, with a list from an earlier version moved over first; None when no
/// history is kept.
fn with_store<T>(app: &AppHandle, work: impl FnOnce(&Path) -> Result<T>) -> Result<Option<T>> {
  let Some(store) = store_path(app)? else {
    return Ok(None);
  };
  let _guard = STORE
    .lock()
    .map_err(|_| anyhow::anyhow!("History lock poisoned"))?;
  store::migrate(&store)?;
  work(&store).map(Some)
}

/// Adds a saved capture and refreshes the tray menu and the Recent Captures window. The list is a
/// convenience, so a failure is logged and the capture itself is unaffected. A recording's or
/// GIF's preview comes from the picture the engine remembered for its notification.
pub fn record(app: &AppHandle, path: &Path, kind: CaptureKind) {
  let preview = match kind {
    CaptureKind::Screenshot => None,
    CaptureKind::Recording | CaptureKind::Gif => {
      crate::thumbnails::peek_remembered(path).map(|pixels| previews::Source {
        rgba: std::sync::Arc::new(pixels.rgba),
        width: pixels.width,
        height: pixels.height,
        premultiplied: true,
      })
    },
  };
  record_with(app, path, kind, preview);
}

/// A saved screenshot, with its notification's picture for the preview.
pub fn record_screenshot(
  app: &AppHandle,
  path: &Path,
  picture: crate::overlay::notification::ThumbnailImage,
) {
  let preview = previews::Source {
    rgba: std::sync::Arc::new(picture.rgba),
    width: picture.width,
    height: picture.height,
    premultiplied: false,
  };
  record_with(app, path, CaptureKind::Screenshot, Some(preview));
}

fn record_with(app: &AppHandle, path: &Path, kind: CaptureKind, preview: Option<previews::Source>) {
  let entry = RecentCapture {
    path: path.to_path_buf(),
    kind,
    saved_at: chrono::Utc::now().timestamp(),
  };
  let recorded = with_store(app, |store| {
    store::add(store, &entry)?;
    Ok(store.to_path_buf())
  });
  match recorded {
    Ok(Some(store)) => {
      if let Some(preview) = preview {
        previews::write_later(&store, &entry, preview);
      }
      tidy_later(app);
    },
    Ok(None) => {},
    Err(error) => {
      tracing::warn!(error = format!("{error:#}"), path = %path.display(), "Failed to add a recent capture");
    },
  }
  crate::app::tray::update_tray_recording_state(app);
}

/// Everything in the history, newest first, without looking for the files.
pub fn entries(app: &AppHandle) -> Vec<RecentCapture> {
  match with_store(app, store::load) {
    Ok(library) => library.unwrap_or_default().captures,
    Err(error) => {
      tracing::warn!(error = format!("{error:#}"), "Failed to read the history");
      Vec::new()
    },
  }
}

/// Captures still on disk, newest first.
#[cfg(test)]
pub fn list(app: &AppHandle) -> Vec<RecentCapture> {
  entries(app)
    .into_iter()
    .filter(|capture| capture.path.is_file())
    .collect()
}

/// The captures the tray menu lists: the newest still on disk.
pub fn menu_list(app: &AppHandle) -> Vec<RecentCapture> {
  let mut drives = presence::Drives::default();
  match with_store(app, |store| store::newest(store, MENU_REACH)) {
    Ok(newest) => newest
      .unwrap_or_default()
      .into_iter()
      .filter(|capture| drives.presence(&capture.path) == Presence::Here)
      .take(MENU)
      .collect(),
    Err(error) => {
      tracing::warn!(
        error = format!("{error:#}"),
        "Failed to read recent captures"
      );
      Vec::new()
    },
  }
}

/// What the History window shows of the entries, once their files were looked up.
pub struct Listing {
  /// Newest first, without those deleted or moved.
  pub captures: Vec<RecentCapture>,
  /// Those whose drive is not connected.
  pub away: HashSet<PathBuf>,
}

/// Looks every capture's file up. A drive that does not answer can hold this up for a long time.
pub fn look_up(entries: Vec<RecentCapture>) -> Listing {
  let mut drives = presence::Drives::default();
  let mut away = HashSet::new();
  let captures = entries
    .into_iter()
    .filter(|capture| match drives.presence(&capture.path) {
      Presence::Here => true,
      Presence::Away => {
        away.insert(capture.path.clone());
        true
      },
      Presence::Moved | Presence::Gone => false,
    })
    .collect();
  Listing { captures, away }
}

/// Forgets deleted captures and the previews nobody needs, on a thread, at most once an hour: the
/// pictures of what was deleted should not stay behind.
pub fn tidy_later(app: &AppHandle) {
  static TIDIED: Mutex<Option<Instant>> = Mutex::new(None);
  // Tests tidy by hand; a thread would race their folders.
  if cfg!(test) {
    return;
  }
  let Ok(mut tidied) = TIDIED.lock() else {
    return;
  };
  if tidied.is_some_and(|at| at.elapsed() < TIDY_EVERY) {
    return;
  }
  *tidied = Some(Instant::now());
  drop(tidied);
  let app = app.clone();
  let spawned = std::thread::Builder::new()
    .name("history-tidy".into())
    .spawn(move || {
      if let Err(error) = tidy(&app) {
        tracing::warn!(error = format!("{error:#}"), "Failed to tidy the history");
      }
    });
  if let Err(error) = spawned {
    tracing::warn!(%error, "Cannot start tidying the history");
  }
}

fn tidy(app: &AppHandle) -> Result<()> {
  let mut drives = presence::Drives::default();
  let mut gone = HashSet::new();
  let mut hidden = HashSet::new();
  // The files are looked up without the lock, so a slow drive never holds up a capture.
  for capture in entries(app) {
    match drives.presence(&capture.path) {
      Presence::Here | Presence::Away => {},
      Presence::Moved => {
        hidden.insert(capture.path);
      },
      Presence::Gone => {
        gone.insert(capture.path);
      },
    }
  }
  with_store(app, |store| {
    // One saved again under the same name meanwhile is not gone.
    gone.retain(|path| !path.is_file());
    if !gone.is_empty() {
      store::remove(store, &gone)?;
    }
    let kept: Vec<RecentCapture> = store::load(store)?
      .captures
      .into_iter()
      .take(PREVIEWS)
      .filter(|capture| !hidden.contains(&capture.path))
      .collect();
    previews::prune(store, &kept);
    Ok(())
  })?;
  Ok(())
}

/// Captures in the save folders the history does not list, to offer once. None when the offer was
/// answered before, or there is nothing to offer. `stop` ends the search early.
pub fn older(app: &AppHandle, stop: impl Fn() -> bool) -> Option<Vec<RecentCapture>> {
  use flinch_settings::edit::FolderTarget;
  let library = match with_store(app, store::load) {
    Ok(library) => library?,
    Err(error) => {
      tracing::warn!(error = format!("{error:#}"), "Failed to read the history");
      return None;
    },
  };
  if library.answered {
    return None;
  }
  let config = crate::config::Config::current(app);
  let roots = [
    FolderTarget::Together,
    FolderTarget::Screenshots,
    FolderTarget::Videos,
  ]
  .map(|target| config.folder_root(target));
  let patterns = older::patterns(config.effective_filename_template());
  let found = older::find(&roots, &library.captures, &patterns, stop);
  if !found.captures.is_empty() {
    return Some(found.captures);
  }
  // From here on every capture is listed as it is saved, so there is nothing to look for again.
  if found.complete
    && let Err(error) = answer_older(app, Vec::new())
  {
    tracing::warn!(
      error = format!("{error:#}"),
      "Failed to note that no older captures exist"
    );
  }
  None
}

/// Adds the older captures the user accepted, none when declined, and never offers again.
pub fn answer_older(app: &AppHandle, accepted: Vec<RecentCapture>) -> Result<()> {
  with_store(app, |store| {
    if !accepted.is_empty() {
      store::merge(store, accepted)?;
    }
    store::answer(store)
  })?;
  Ok(())
}

/// Where the listed captures' previews are kept, when there is a list at all.
pub fn preview_folder(app: &AppHandle) -> Option<PathBuf> {
  match store_path(app) {
    Ok(store) => store.as_deref().and_then(previews::folder),
    Err(error) => {
      tracing::warn!(%error, "Failed to find the recent captures list");
      None
    },
  }
}

/// Drops one capture, for example after it was found missing or deleted. The file
/// itself stays.
pub fn forget(app: &AppHandle, path: &Path) {
  let forgotten = with_store(app, |store| {
    let removed = store::remove(store, &HashSet::from([path.to_path_buf()]))?;
    previews::remove(store, &removed);
    Ok(())
  });
  if let Err(error) = forgotten {
    tracing::warn!(
      error = format!("{error:#}"),
      "Failed to remove a recent capture"
    );
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
  Open,
  Copy,
  Show,
  /// Screenshots only: shows it in a pin window.
  Pin,
  /// Moves the file to the Recycle Bin or trash and takes it off the list.
  Delete,
  /// Takes it off the list alone, for one whose drive is not connected.
  Forget,
}

/// A listed capture cannot be used: says why, and takes a deleted one off the list. One whose drive
/// is not connected, or whose whole folder is missing, may come back.
pub fn report_missing(app: &AppHandle, path: &Path, presence: Presence) {
  tracing::warn!(path = %path.display(), ?presence, "Recent capture is not on disk");
  if presence == Presence::Gone {
    forget(app, path);
  }
  crate::app::tray::update_tray_recording_state(app);
  let labels = crate::i18n::tray(&crate::i18n::get_lang(app));
  let body = if presence == Presence::Away {
    "recent_error_away"
  } else {
    "recent_error_missing"
  };
  crate::notifications::show_error(app, labels.recent, body);
}

/// Where a capture's file is now.
pub fn presence(path: &Path) -> Presence {
  presence::Drives::default().presence(path)
}

/// Runs a tray action on a listed capture. Each failure is reported to the user, and a capture
/// that is no longer on disk leaves the list.
pub async fn act(app: AppHandle, capture: RecentCapture, action: Action) {
  let lang = crate::i18n::get_lang(&app);
  let labels = crate::i18n::tray(&lang);
  if action == Action::Forget {
    forget(&app, &capture.path);
    crate::app::tray::update_tray_recording_state(&app);
    return;
  }
  let path = capture.path.clone();
  match tokio::task::spawn_blocking(move || presence(&path)).await {
    Ok(Presence::Here) => {},
    Ok(presence) => {
      report_missing(&app, &capture.path, presence);
      return;
    },
    // The action itself then says what is wrong with the file.
    Err(error) => tracing::error!(%error, "Cannot look a capture up"),
  }
  let (result, body_key) = match action {
    Action::Open => (
      crate::app::platform::open_target(capture.path.to_string_lossy().into_owned())
        .await
        .map_err(|error| error.to_string()),
      "recent_error_open",
    ),
    Action::Show => (
      crate::app::platform::reveal_in_folder(capture.path.clone())
        .await
        .map_err(|error| error.to_string()),
      "recent_error_folder",
    ),
    Action::Copy => (copy(&app, &capture).await, "recent_error_copy"),
    Action::Pin => (pin(&app, &capture).await, "notification_error_pin"),
    Action::Delete => (
      trash::move_to_trash(capture.path.clone()).await,
      "recent_error_delete",
    ),
    Action::Forget => (Ok(()), "recent_error_delete"),
  };
  match result {
    Ok(()) if action == Action::Copy => notify_copied(&app, labels, &capture.path).await,
    Ok(()) if action == Action::Delete => {
      forget(&app, &capture.path);
      crate::app::tray::update_tray_recording_state(&app);
    },
    Ok(()) => {},
    Err(error) => {
      tracing::error!(%error, ?action, path = %capture.path.display(), "Recent capture action failed");
      crate::notifications::show_error(&app, labels.recent, body_key);
    },
  }
}

/// The copied file's name with its thumbnail, as when it was saved.
async fn notify_copied(app: &AppHandle, labels: &crate::i18n::TrayLabels, path: &Path) {
  let name = path
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_default();
  crate::notifications::show_file(app, labels.recent_copied, &name, path.to_path_buf()).await;
}

/// The same as right after capture: screenshots as the image plus the file, or the file alone when
/// too large; recordings and GIFs as the file.
async fn copy(app: &AppHandle, capture: &RecentCapture) -> Result<(), String> {
  let large_screenshot = capture.kind == CaptureKind::Screenshot && {
    // Read only the header first: a huge screenshot is never decoded just to be refused.
    let path = capture.path.clone();
    let size = tokio::task::spawn_blocking(move || image::image_dimensions(&path))
      .await
      .map_err(|error| format!("Image size task failed: {error}"))?
      .map_err(|error| format!("Failed to read {}: {error}", capture.path.display()))?;
    !crate::commands::clipboard::fits_clipboard_image(size.0, size.1)
  };
  if capture.kind != CaptureKind::Screenshot || large_screenshot {
    return crate::commands::clipboard::copy_file_to_clipboard_with_retry(
      app,
      capture.path.clone(),
    )
    .await;
  }
  let path = capture.path.clone();
  let image =
    tokio::task::spawn_blocking(move || image::open(&path).map(|image| image.into_rgba8()))
      .await
      .map_err(|error| format!("Image decoding task failed: {error}"))?
      .map_err(|error| format!("Failed to read {}: {error}", capture.path.display()))?;
  let (width, height) = image.dimensions();
  crate::commands::clipboard::copy_screenshot_to_clipboard_with_retry(
    app,
    width,
    height,
    std::sync::Arc::new(image.into_raw()),
    capture.path.clone(),
  )
  .await
}

/// Largest screenshot a pin decodes: about four 4K screens.
const PIN_PIXELS: u64 = 64_000_000;

/// Pins a saved screenshot, decoded off the UI thread; on Windows and macOS it opens centered on
/// the pointer's monitor, on Linux where the desktop places it.
async fn pin(app: &AppHandle, capture: &RecentCapture) -> Result<(), String> {
  if capture.kind != CaptureKind::Screenshot {
    return Err("Only screenshots can be pinned".into());
  }
  let path = capture.path.clone();
  let image = tokio::task::spawn_blocking(move || -> Result<image::RgbaImage, String> {
    let (width, height) = image::image_dimensions(&path)
      .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    if u64::from(width) * u64::from(height) > PIN_PIXELS {
      return Err(format!("{width}x{height} is too large to pin"));
    }
    image::open(&path)
      .map(|image| image.into_rgba8())
      .map_err(|error| format!("Failed to read {}: {error}", path.display()))
  })
  .await
  .map_err(|error| format!("Image decoding task failed: {error}"))??;
  let (width, height) = image.dimensions();
  let image = crate::overlay::pin::PinImage {
    rgba: std::sync::Arc::new(image.into_raw()),
    width,
    height,
  };
  #[cfg(any(windows, target_os = "macos"))]
  crate::overlay::pin::open(app, image, crate::overlay::pin::Placement::Centered);
  #[cfg(target_os = "linux")]
  crate::overlay::pin::open(app, image);
  Ok(())
}

/// The save folders to offer, each by an id and the kind that saves there: one for everything, or
/// screenshots (with GIFs) and videos apart.
pub fn save_folders(
  mode: crate::config::SaveLocationMode,
) -> &'static [(&'static str, Option<CaptureKind>)] {
  match mode {
    crate::config::SaveLocationMode::SingleFolder => &[("", None)],
    crate::config::SaveLocationMode::SystemFolders => &[
      ("image", Some(CaptureKind::Screenshot)),
      ("video", Some(CaptureKind::Recording)),
    ],
  }
}

/// The kind a folder id from [`save_folders`] stands for; None is the newest capture's.
pub fn folder_kind(id: &str) -> Option<CaptureKind> {
  match id {
    "image" => Some(CaptureKind::Screenshot),
    "video" => Some(CaptureKind::Recording),
    _ => None,
  }
}

/// The folder a kind of capture saves to now, including the current subfolder when one
/// exists; the saving folder before any subfolder otherwise (no subfolder, or none created yet for
/// this period). The screenshots folder without a kind, when nothing is listed yet.
pub fn captures_folder(
  config: &crate::config::Config,
  kind: Option<CaptureKind>,
  exists: impl Fn(&Path) -> bool,
) -> PathBuf {
  use crate::config::CaptureType;
  use flinch_settings::edit::FolderTarget;
  let current = config.resolve_capture_path(match kind {
    Some(CaptureKind::Recording) => CaptureType::Video,
    Some(CaptureKind::Gif) => CaptureType::Gif,
    _ => CaptureType::Screenshot,
  });
  if exists(&current) {
    return current;
  }
  let target = match (config.save_location_mode, kind) {
    (crate::config::SaveLocationMode::SingleFolder, _) => FolderTarget::Together,
    (_, Some(CaptureKind::Recording)) => FolderTarget::Videos,
    _ => FolderTarget::Screenshots,
  };
  config.folder_root(target)
}

/// Opens the folder `kind` saves to, or the newest capture's, reporting a folder that cannot be
/// opened.
pub async fn open_folder(app: AppHandle, kind: Option<CaptureKind>) {
  let kind = kind.or_else(|| menu_list(&app).first().map(|capture| capture.kind));
  let config = crate::config::Config::current(&app);
  let folder =
    match crate::app::runtime::spawn_blocking(move || captures_folder(&config, kind, Path::is_dir))
      .await
    {
      Ok(folder) => folder,
      Err(error) => {
        tracing::error!(%error, "Failed to resolve the captures folder");
        let labels = crate::i18n::tray(&crate::i18n::get_lang(&app));
        crate::notifications::show_error(&app, labels.recent, "recent_error_folder");
        return;
      },
    };
  if let Err(error) = crate::app::platform::open_target(folder.to_string_lossy().into_owned()).await
  {
    tracing::error!(%error, folder = %folder.display(), "Failed to open the captures folder");
    let labels = crate::i18n::tray(&crate::i18n::get_lang(&app));
    crate::notifications::show_error(&app, labels.recent, "recent_error_folder");
  }
}

/// Longest file name a Windows menu shows before shortening it in the middle; Linux lists
/// captures only in the Recent Captures window.
#[cfg(windows)]
const NAME_LIMIT: usize = 44;

/// The file name as a menu shows it: shortened in the middle when long, so the start (date) and
/// the end (app, type and extension) stay readable, with `&` escaped so Windows does not turn it
/// into a keyboard shortcut.
#[cfg(windows)]
pub fn menu_name(path: &Path) -> String {
  let name = path
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_else(|| path.display().to_string());
  let characters: Vec<char> = name.chars().collect();
  let name = if characters.len() > NAME_LIMIT {
    let head = (NAME_LIMIT - 1) / 2;
    let tail = NAME_LIMIT - 1 - head;
    format!(
      "{}…{}",
      characters[..head].iter().collect::<String>(),
      characters[characters.len() - tail..]
        .iter()
        .collect::<String>()
    )
  } else {
    name
  };
  name.replace('&', "&&")
}

/// Shorten a file name in the middle to fit `max`, keeping a little more of its end, where the
/// app, kind and extension are.
pub fn fit_middle(name: &str, max: f32, mut measure: impl FnMut(&str) -> f32) -> String {
  if measure(name) <= max {
    return name.to_owned();
  }
  let chars: Vec<char> = name.chars().collect();
  let shortened = |kept: usize| {
    let head = kept * 2 / 5;
    let tail = kept - head;
    let mut text: String = chars[..head].iter().collect();
    text.push('…');
    text.extend(&chars[chars.len() - tail..]);
    text
  };
  // The longest shortening that fits; measured widths grow with the characters kept.
  let (mut low, mut high) = (0, chars.len().saturating_sub(1));
  while low < high {
    let middle = (low + high).div_ceil(2);
    if measure(&shortened(middle)) <= max {
      low = middle;
    } else {
      high = middle - 1;
    }
  }
  shortened(low)
}

/// The menu label's time: the time alone for today, otherwise the short date too.
pub fn saved_label(saved_at: i64) -> String {
  time_label(saved_at, |date| date != chrono::Local::now().date_naive())
}

/// The time alone, for a tile under a day heading that already names the day.
pub fn clock_label(saved_at: i64) -> String {
  time_label(saved_at, |_| false)
}

/// The time, with the date first when `with_date` says so, both in the user's Windows format.
#[cfg(windows)]
fn time_label(saved_at: i64, with_date: impl FnOnce(chrono::NaiveDate) -> bool) -> String {
  use chrono::{Datelike, Local, TimeZone, Timelike};
  let Some(saved) = Local.timestamp_opt(saved_at, 0).single() else {
    return String::new();
  };
  let time = windows::Win32::Foundation::SYSTEMTIME {
    wYear: saved.year() as u16,
    wMonth: saved.month() as u16,
    wDay: saved.day() as u16,
    wHour: saved.hour() as u16,
    wMinute: saved.minute() as u16,
    ..Default::default()
  };
  let clock = format_windows(|buffer| {
    // SAFETY: Windows writes at most buffer.len() UTF-16 units into the live buffer.
    unsafe {
      windows::Win32::Globalization::GetTimeFormatEx(
        windows::core::PCWSTR::null(),
        windows::Win32::Globalization::TIME_NOSECONDS,
        Some(&time),
        None,
        Some(buffer),
      )
    }
  })
  .unwrap_or_else(|| format!("{:02}:{:02}", saved.hour(), saved.minute()));
  if !with_date(saved.date_naive()) {
    return clock;
  }
  let date = format_windows(|buffer| {
    // SAFETY: Windows writes at most buffer.len() UTF-16 units into the live buffer.
    unsafe {
      windows::Win32::Globalization::GetDateFormatEx(
        windows::core::PCWSTR::null(),
        windows::Win32::Globalization::DATE_SHORTDATE,
        Some(&time),
        None,
        Some(buffer),
        None,
      )
    }
  })
  .unwrap_or_else(|| saved.format("%Y-%m-%d").to_string());
  format!("{date} {clock}")
}

/// The time, with the date first when `with_date` says so, both in the user's macOS formats
/// (Language & Region, 12- or 24-hour time).
#[cfg(target_os = "macos")]
fn time_label(saved_at: i64, with_date: impl FnOnce(chrono::NaiveDate) -> bool) -> String {
  use chrono::{Local, TimeZone};
  use objc2_foundation::{NSDate, NSDateFormatter, NSDateFormatterStyle};
  let Some(saved) = Local.timestamp_opt(saved_at, 0).single() else {
    return String::new();
  };
  let formatter = NSDateFormatter::new();
  formatter.setTimeStyle(NSDateFormatterStyle::ShortStyle);
  if with_date(saved.date_naive()) {
    formatter.setDateStyle(NSDateFormatterStyle::ShortStyle);
  }
  let date = NSDate::dateWithTimeIntervalSince1970(saved_at as f64);
  formatter.stringFromDate(&date).to_string()
}

/// The time, with the date first when `with_date` says so. Linux has no system short-date format
/// to read here, so these are the same formats Windows falls back to.
#[cfg(target_os = "linux")]
fn time_label(saved_at: i64, with_date: impl FnOnce(chrono::NaiveDate) -> bool) -> String {
  use chrono::{Local, TimeZone, Timelike};
  let Some(saved) = Local.timestamp_opt(saved_at, 0).single() else {
    return String::new();
  };
  let clock = format!("{:02}:{:02}", saved.hour(), saved.minute());
  if !with_date(saved.date_naive()) {
    return clock;
  }
  format!("{} {clock}", saved.format("%Y-%m-%d"))
}

#[cfg(windows)]
fn format_windows(call: impl FnOnce(&mut [u16]) -> i32) -> Option<String> {
  let mut buffer = [0u16; 64];
  let written = call(&mut buffer);
  if written <= 1 {
    tracing::warn!("Windows could not format a capture time");
    return None;
  }
  Some(String::from_utf16_lossy(&buffer[..written as usize - 1]))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn entry(name: &str, kind: CaptureKind, saved_at: i64) -> RecentCapture {
    RecentCapture {
      path: PathBuf::from(name),
      kind,
      saved_at,
    }
  }

  fn isolated(folder: &Path) -> AppHandle {
    let app = AppHandle::isolated(
      crate::config::Config {
        language: "en".into(),
        ..Default::default()
      },
      PathBuf::new(),
    );
    app.isolate_config_path(folder.join("config.json"));
    app
  }

  fn listed(app: &AppHandle) -> Vec<String> {
    entries(app)
      .iter()
      .filter_map(|capture| Some(capture.path.file_name()?.to_string_lossy().into_owned()))
      .collect()
  }

  /// A path on a drive that is not there.
  fn unplugged() -> PathBuf {
    if cfg!(windows) {
      ('D'..='Z')
        .map(|letter| PathBuf::from(format!(r"{letter}:\")))
        .find(|root| !root.exists())
        .expect("a free drive letter")
        .join("usb.png")
    } else {
      PathBuf::from("/run/media/nobody/flinch-test/usb.png")
    }
  }

  #[test]
  fn captures_past_the_old_limit_stay_and_the_menu_shows_the_newest_on_disk() {
    let folder = tempfile::tempdir().unwrap();
    let app = isolated(folder.path());
    for index in 0..130 {
      let path = folder.path().join(format!("{index}.png"));
      std::fs::write(&path, b"png").unwrap();
      record(&app, &path, CaptureKind::Screenshot);
    }
    record(&app, &unplugged(), CaptureKind::Screenshot);
    std::fs::remove_file(folder.path().join("128.png")).unwrap();
    assert_eq!(entries(&app).len(), 131);
    let menu: Vec<_> = menu_list(&app)
      .iter()
      .map(|capture| capture.path.file_stem().unwrap().to_owned())
      .collect();
    assert_eq!(menu, ["129", "127", "126", "125", "124"]);
  }

  #[test]
  fn a_capture_on_an_unplugged_drive_is_never_forgotten_on_its_own() {
    let folder = tempfile::tempdir().unwrap();
    let app = isolated(folder.path());
    let usb = unplugged();
    let deleted = folder.path().join("deleted.png");
    let renamed = folder.path().join("month").join("renamed.png");
    record(&app, &usb, CaptureKind::Screenshot);
    record(&app, &deleted, CaptureKind::Screenshot);
    record(&app, &renamed, CaptureKind::Screenshot);
    let previews = preview_folder(&app).unwrap();
    std::fs::create_dir_all(&previews).unwrap();
    for capture in entries(&app) {
      std::fs::write(previews::file(&previews, &capture), b"png").unwrap();
    }
    let listing = look_up(entries(&app));
    assert_eq!(listing.captures.len(), 1, "only the unplugged one is shown");
    assert!(listing.away.contains(&usb));
    tidy(&app).unwrap();
    let mut left = listed(&app);
    left.sort();
    assert_eq!(left, ["renamed.png", "usb.png"]);
    assert_eq!(
      std::fs::read_dir(&previews).unwrap().count(),
      1,
      "no picture of a deleted capture stays"
    );
    // The folder comes back, and its capture with it.
    std::fs::create_dir(folder.path().join("month")).unwrap();
    std::fs::write(&renamed, b"png").unwrap();
    assert_eq!(look_up(entries(&app)).captures.len(), 2);
  }

  #[tokio::test]
  async fn an_unplugged_capture_says_so_and_leaves_only_when_asked() {
    let folder = tempfile::tempdir().unwrap();
    let app = isolated(folder.path());
    let usb = unplugged();
    record(&app, &usb, CaptureKind::Screenshot);
    let capture = entries(&app).remove(0);
    for action in [Action::Open, Action::Delete] {
      act(app.clone(), capture.clone(), action).await;
    }
    assert_eq!(listed(&app), ["usb.png"]);
    let away = crate::i18n::native_settings("en", "recent_error_away").unwrap();
    let requests = app
      .try_state::<crate::overlay::notification::NotificationManager>()
      .expect("notifications")
      .take_test_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.body == away));
    act(app.clone(), capture, Action::Forget).await;
    assert!(listed(&app).is_empty());
  }

  #[tokio::test]
  async fn forgetting_a_capture_that_came_back_keeps_its_file() {
    let folder = tempfile::tempdir().unwrap();
    let app = isolated(folder.path());
    let path = folder.path().join("a.png");
    std::fs::write(&path, b"png").unwrap();
    record(&app, &path, CaptureKind::Screenshot);
    let capture = entries(&app).remove(0);
    act(app.clone(), capture, Action::Forget).await;
    assert!(listed(&app).is_empty());
    assert!(path.is_file());
  }

  #[test]
  fn older_captures_are_offered_until_answered() {
    let folder = tempfile::tempdir().unwrap();
    let saves = folder.path().join("saves");
    std::fs::create_dir(&saves).unwrap();
    let text = |name: &str| Some(folder.path().join(name).to_string_lossy().into_owned());
    let app = AppHandle::isolated(
      crate::config::Config {
        custom_single_folder: text("saves"),
        custom_screenshots_folder: text("saves"),
        custom_videos_folder: text("saves"),
        ..Default::default()
      },
      PathBuf::new(),
    );
    app.isolate_config_path(folder.path().join("config.json"));
    let old = saves.join("2026-01-02_03-04-05-006_chrome_screenshot.png");
    std::fs::write(&old, b"png").unwrap();
    assert_eq!(older(&app, || false).map(|found| found.len()), Some(1));
    let found = older(&app, || false).expect("asked again until answered");
    answer_older(&app, found).unwrap();
    assert_eq!(entries(&app)[0].path, old);
    std::fs::write(
      saves.join("2026-01-03_03-04-05-006_chrome_screenshot.png"),
      b"png",
    )
    .unwrap();
    assert!(older(&app, || false).is_none(), "never asked twice");
  }

  #[test]
  fn with_nothing_older_the_folders_are_searched_once() {
    let folder = tempfile::tempdir().unwrap();
    let text = Some(folder.path().join("none").to_string_lossy().into_owned());
    let app = AppHandle::isolated(
      crate::config::Config {
        custom_single_folder: text.clone(),
        custom_screenshots_folder: text.clone(),
        custom_videos_folder: text,
        ..Default::default()
      },
      PathBuf::new(),
    );
    app.isolate_config_path(folder.path().join("config.json"));
    assert!(older(&app, || false).is_none());
    assert!(with_store(&app, store::load).unwrap().unwrap().answered);
  }

  #[test]
  fn the_captures_folder_follows_the_newest_capture_and_the_saving_mode() {
    let mut config = crate::config::Config::default();
    config.custom_screenshots_folder = Some(r"C:Shots".into());
    config.custom_videos_folder = Some(r"C:Clips".into());
    config.custom_single_folder = Some(r"C:All".into());
    config.save_location_mode = crate::config::SaveLocationMode::SystemFolders;
    let recording = entry("a.mp4", CaptureKind::Recording, 1);
    let gif = entry("a.gif", CaptureKind::Gif, 1);
    let all = |_: &Path| true;
    assert_eq!(
      captures_folder(&config, None, all),
      PathBuf::from(r"C:Shots")
    );
    assert_eq!(
      captures_folder(&config, Some(gif.kind), all),
      PathBuf::from(r"C:Shots")
    );
    assert_eq!(
      captures_folder(&config, Some(recording.kind), all),
      PathBuf::from(r"C:Clips")
    );
    config.save_location_mode = crate::config::SaveLocationMode::SingleFolder;
    config.single_folder_subfolder_template = Some(String::new());
    assert_eq!(
      captures_folder(&config, Some(recording.kind), all),
      PathBuf::from(r"C:All")
    );
  }

  #[test]
  fn the_captures_folder_opens_the_current_subfolder_when_it_exists() {
    let config = crate::config::Config {
      save_location_mode: crate::config::SaveLocationMode::SingleFolder,
      custom_single_folder: Some(r"C:All".into()),
      single_folder_subfolder_template: Some("Captures".into()),
      ..Default::default()
    };
    let shot = entry("a.png", CaptureKind::Screenshot, 1);
    let subfolder = PathBuf::from(r"C:All").join("Captures");
    // The old behavior opened the root even with the subfolder in place.
    assert_eq!(
      captures_folder(&config, Some(shot.kind), |path| path == subfolder),
      subfolder
    );
    // A subfolder not created yet (a new month before its first capture) is not created
    // just to be opened; the root opens instead.
    assert_eq!(
      captures_folder(&config, Some(shot.kind), |_| false),
      PathBuf::from(r"C:All")
    );
    let dated = crate::config::Config {
      single_folder_subfolder_template: None,
      ..config
    };
    let opened = captures_folder(&dated, None, |_| true);
    assert_eq!(opened.parent(), Some(Path::new(r"C:All")));
    assert_ne!(opened, PathBuf::from(r"C:All"));
  }

  #[tokio::test]
  async fn a_missing_capture_leaves_the_isolated_list_and_is_reported() {
    let folder = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
      language: "en".into(),
      ..Default::default()
    };
    let app = AppHandle::isolated(config, PathBuf::new());
    app.isolate_config_path(folder.path().join("config.json"));
    let kept = folder.path().join("kept.png");
    std::fs::write(&kept, b"png").unwrap();
    let gone = folder.path().join("gone.png");
    std::fs::write(&gone, b"png").unwrap();
    record(&app, &kept, CaptureKind::Screenshot);
    record(&app, &gone, CaptureKind::Screenshot);
    assert_eq!(list(&app).len(), 2);
    std::fs::remove_file(&gone).unwrap();
    assert_eq!(list(&app).len(), 1, "a deleted file is never listed");
    act(
      app.clone(),
      entry(&gone.to_string_lossy(), CaptureKind::Screenshot, 2),
      Action::Open,
    )
    .await;
    assert_eq!(entries(&app).len(), 1);
    let missing =
      crate::i18n::native_settings(&crate::i18n::get_lang(&app), "recent_error_missing").unwrap();
    let requests = app
      .try_state::<crate::overlay::notification::NotificationManager>()
      .expect("notifications")
      .take_test_requests();
    assert!(
      requests.iter().any(|request| request.body == missing),
      "{:?}",
      requests
        .iter()
        .map(|r| (&r.title, &r.body))
        .collect::<Vec<_>>()
    );
  }

  #[tokio::test]
  async fn only_a_readable_screenshot_can_be_pinned_and_failures_are_reported() {
    let folder = tempfile::tempdir().unwrap();
    let app = AppHandle::isolated(
      crate::config::Config {
        language: "en".into(),
        ..Default::default()
      },
      PathBuf::new(),
    );
    let video = folder.path().join("clip.mp4");
    std::fs::write(&video, b"mp4").unwrap();
    let damaged = folder.path().join("damaged.png");
    std::fs::write(&damaged, b"not a png").unwrap();
    for capture in [
      entry(&video.to_string_lossy(), CaptureKind::Recording, 1),
      entry(&damaged.to_string_lossy(), CaptureKind::Screenshot, 2),
    ] {
      act(app.clone(), capture, Action::Pin).await;
    }
    let failed =
      crate::i18n::native_settings(&crate::i18n::get_lang(&app), "notification_error_pin").unwrap();
    let requests = app
      .try_state::<crate::overlay::notification::NotificationManager>()
      .expect("notifications")
      .take_test_requests();
    assert_eq!(
      requests
        .iter()
        .filter(|request| request.body == failed)
        .count(),
      2
    );
  }

  /// The isolated app has no clipboard, so every copy fails before reaching the system one.
  #[tokio::test]
  async fn a_failed_copy_of_every_kind_is_reported_and_keeps_the_capture_listed() {
    let folder = tempfile::tempdir().unwrap();
    let app = AppHandle::isolated(
      crate::config::Config {
        language: "en".into(),
        ..Default::default()
      },
      PathBuf::new(),
    );
    app.isolate_config_path(folder.path().join("config.json"));
    let screenshot = folder.path().join("shot.png");
    image::RgbaImage::from_pixel(8, 6, image::Rgba([1, 2, 3, 255]))
      .save(&screenshot)
      .unwrap();
    let damaged = folder.path().join("damaged.png");
    std::fs::write(&damaged, b"not a png").unwrap();
    let recording = folder.path().join("clip.mp4");
    std::fs::write(&recording, b"mp4").unwrap();
    let gif = folder.path().join("loop.gif");
    std::fs::write(&gif, b"gif").unwrap();
    let cases = [
      (&screenshot, CaptureKind::Screenshot),
      (&damaged, CaptureKind::Screenshot),
      (&recording, CaptureKind::Recording),
      (&gif, CaptureKind::Gif),
    ];
    for (path, kind) in cases {
      record(&app, path, kind);
    }
    let failed =
      crate::i18n::native_settings("en", "recent_error_copy").expect("copy failure text");
    let title = crate::i18n::tray("en").recent;
    let notifications = app
      .try_state::<crate::overlay::notification::NotificationManager>()
      .expect("notifications");
    for (path, kind) in cases {
      assert!(
        copy(&app, &entry(&path.to_string_lossy(), kind, 1))
          .await
          .is_err()
      );
      act(
        app.clone(),
        entry(&path.to_string_lossy(), kind, 1),
        Action::Copy,
      )
      .await;
      let requests = notifications.take_test_requests();
      assert_eq!(requests.len(), 1, "{path:?}");
      assert_eq!(requests[0].title, title);
      assert_eq!(requests[0].body, failed);
      assert!(
        requests[0].critical,
        "failures bypass notification preferences"
      );
    }
    let damaged_error = copy(
      &app,
      &entry(&damaged.to_string_lossy(), CaptureKind::Screenshot, 1),
    )
    .await
    .unwrap_err();
    assert!(damaged_error.contains("damaged.png"), "{damaged_error}");
    let unavailable = copy(
      &app,
      &entry(&recording.to_string_lossy(), CaptureKind::Recording, 1),
    )
    .await
    .unwrap_err();
    assert!(
      unavailable.contains("Clipboard is unavailable"),
      "{unavailable}"
    );
    // A failed action never drops a capture that is still on disk.
    assert_eq!(list(&app).len(), cases.len());
    forget(&app, &gif);
    assert_eq!(list(&app).len(), cases.len() - 1);
    assert!(list(&app).iter().all(|capture| capture.path != gif));
  }

  #[test]
  fn without_an_isolated_settings_path_nothing_is_kept() {
    let folder = tempfile::tempdir().unwrap();
    let app = AppHandle::isolated(crate::config::Config::default(), PathBuf::new());
    let path = folder.path().join("a.png");
    std::fs::write(&path, b"png").unwrap();
    record(&app, &path, CaptureKind::Screenshot);
    forget(&app, &path);
    assert!(list(&app).is_empty());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
  }

  #[tokio::test]
  async fn a_copied_capture_notifies_with_its_name_and_thumbnail() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder
      .path()
      .join("2026-11-08_14-32-05_Discord_screenshot.png");
    image::RgbaImage::from_pixel(48, 27, image::Rgba([47, 217, 47, 255]))
      .save(&path)
      .unwrap();
    let app = AppHandle::isolated(
      crate::config::Config {
        language: "en".into(),
        notifications_enabled: true,
        ..Default::default()
      },
      PathBuf::new(),
    );
    let labels = crate::i18n::tray("en");
    notify_copied(&app, labels, &path).await;
    let requests = app
      .try_state::<crate::overlay::notification::NotificationManager>()
      .expect("notifications")
      .take_test_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].title, labels.recent_copied);
    assert_eq!(
      requests[0].body,
      "2026-11-08_14-32-05_Discord_screenshot.png"
    );
    let thumbnail = requests[0]
      .thumbnail
      .as_ref()
      .expect("the copied capture's thumbnail");
    assert_eq!(&thumbnail.rgba[..4], &[47, 217, 47, 255]);
  }

  #[test]
  fn long_names_lose_their_middle_and_keep_more_of_the_end() {
    let measure = |text: &str| text.chars().count() as f32 * 10.0;
    assert_eq!(fit_middle("short.png", 200.0, measure), "short.png");
    let name = "2026-11-08_14-32-05_Discord_screenshot.png";
    let fitted = fit_middle(name, 200.0, measure);
    assert_eq!(fitted, "2026-11…reenshot.png");
    assert_eq!(fitted.chars().count(), 20, "as long as fits");
    assert_eq!(
      fit_middle("ab", 5.0, measure),
      "…",
      "nothing fits but the ellipsis"
    );
    assert_eq!(
      fit_middle("日本語のスクリーンショット.png", 100.0, measure)
        .chars()
        .count(),
      10
    );
  }

  #[cfg(windows)]
  #[test]
  fn menu_names_keep_both_ends_of_long_names_and_escape_ampersands() {
    assert_eq!(
      menu_name(Path::new(
        "Shots/2026-11-08_14-32-05_Discord_screenshot.png"
      )),
      "2026-11-08_14-32-05_Discord_screenshot.png"
    );
    let long = menu_name(Path::new(
      "Shots/2026-11-08_14-32-05_Visual Studio Code - flinch_screenshot.png",
    ));
    assert_eq!(long.chars().count(), NAME_LIMIT);
    assert!(long.starts_with("2026-11-08_14-32-05_"), "{long}");
    assert!(long.ends_with("_screenshot.png"), "{long}");
    assert!(long.contains('…'));
    assert_eq!(menu_name(Path::new("Tom & Jerry.gif")), "Tom && Jerry.gif");
    assert_eq!(
      menu_name(Path::new("日本語のアプリ.mp4")),
      "日本語のアプリ.mp4"
    );
  }

  /// A settings "folder" that is really a file: every read and write of the list fails, and the
  /// capture itself is never affected; the tray just shows nothing.
  #[test]
  fn an_unwritable_list_is_logged_and_never_blocks_a_capture() {
    let folder = tempfile::tempdir().unwrap();
    let blocker = folder.path().join("not-a-folder");
    std::fs::write(&blocker, b"file").unwrap();
    let app = AppHandle::isolated(crate::config::Config::default(), PathBuf::new());
    app.isolate_config_path(blocker.join("config.json"));
    let capture = folder.path().join("a.png");
    std::fs::write(&capture, b"png").unwrap();
    record(&app, &capture, CaptureKind::Screenshot);
    assert!(list(&app).is_empty());
    forget(&app, &capture);
    assert!(capture.exists());
    assert_eq!(std::fs::read(&blocker).unwrap(), b"file");
    // A history that cannot be read (a folder in its place) is an empty list, not an error.
    let as_folder = tempfile::tempdir().unwrap();
    std::fs::create_dir(as_folder.path().join(store::FILE)).unwrap();
    let app = isolated(as_folder.path());
    assert!(entries(&app).is_empty() && menu_list(&app).is_empty());
  }

  #[cfg(windows)]
  #[test]
  fn names_and_times_fall_back_when_windows_cannot_format_them() {
    assert_eq!(menu_name(Path::new("..")), "..");
    assert_eq!(saved_label(i64::MAX), "");
    assert_eq!(format_windows(|_| 0), None);
    assert_eq!(format_windows(|_| 1), None);
    assert_eq!(
      format_windows(|buffer| {
        buffer[..3].copy_from_slice(&[u16::from(b'1'), u16::from(b'2'), 0]);
        3
      })
      .as_deref(),
      Some("12")
    );
  }

  #[test]
  fn labels_show_the_time_today_and_the_date_before() {
    let now = chrono::Utc::now().timestamp();
    let today = saved_label(now);
    assert!(today.chars().any(|c| c.is_ascii_digit()), "{today}");
    let older = saved_label(now - 3 * 24 * 60 * 60);
    assert!(older.len() > today.len(), "{older} vs {today}");
  }
}
