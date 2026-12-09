// Recording overlay module - independent overlay for recording indicator
//
// ## Module Structure
// - `manager/` - HUD and area selection (Win32 windows)
// - `linux` - The border and toolbar on Linux layer shells
// - `events` - Recording status enum
// - `commands` - Recording command types

mod commands;
pub mod events;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::FillsOutput;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
pub mod manager;

use anyhow::Result;
use std::sync::Arc;
use std::time::Instant;

pub use commands::AreaRecordingResult;

/// Show the recording HUD overlay (fire-and-forget Win32 layered window).
/// Spawns its own thread — returns immediately.
///
/// All video recording modes use the same fullscreen border+toolbar overlay.
/// When `selection_rect` is `None` (fullscreen recording), the manager uses the
/// full virtual desktop bounds so multi-monitor fullscreen capture stays aligned
/// with the area-recording path.
#[cfg(windows)]
pub async fn show_recording_hud(
  start_time: Instant,
  selection_rect: Option<(f64, f64, f64, f64)>,
  _screen_width: Option<u32>,
  _screen_height: Option<u32>,
  controls: Option<Arc<crate::state::RecordingControls>>,
  lang: String,
) -> Result<()> {
  let controls = controls.ok_or_else(|| anyhow::anyhow!("controls required for recording HUD"))?;

  if let Some((x1, y1, x2, y2)) = selection_rect {
    manager::start_area_recording_hud(x1, y1, x2, y2, start_time, controls, lang)
  } else {
    manager::start_recording_hud(start_time, controls, lang)
  }
}

/// Hide the recording HUD overlay.
/// The Win32 HUD is self-closing (monitors stop_flag), so this is a no-op.
pub async fn hide_recording_hud() -> Result<()> {
  // The Win32 HUD thread polls stop_flag and closes itself.
  // The caller already sets stop_flag before calling this.
  Ok(())
}

/// Update the recording HUD with new timer state.
/// The Win32 HUD manages its own timer internally, so this is a no-op.
pub async fn update_recording_hud(_elapsed_ms: u64, _is_paused: bool) -> Result<()> {
  // The Win32 HUD thread reads start_time and pause_flag directly.
  Ok(())
}

/// Show the self-contained area recording selection overlay (Win32 WndProc).
/// Returns coordinates when selection is made.
#[cfg(windows)]
pub async fn show_area_recording_selection(
  width: u32,
  height: u32,
  rgba: Arc<Vec<u8>>,
  vd_offset_x: i32,
  vd_offset_y: i32,
  options: crate::overlay::SelectionOptions,
) -> Result<Option<AreaRecordingResult>> {
  tokio::task::spawn_blocking(move || {
    manager::area_selection::show_area_recording_selection(
      width,
      height,
      rgba,
      vd_offset_x,
      vd_offset_y,
      options,
    )
  })
  .await
  .map_err(|e| anyhow::anyhow!("Task join error: {}", e))?
}

/// The recording border and toolbar on Linux, around an area recording on desktops with a
/// layer shell (`linux.rs`). A full-screen recording leaves them no room outside what is
/// recorded, so it keeps the recording notice and the tray, as GNOME does for every recording.
#[cfg(target_os = "linux")]
pub async fn show_recording_hud(
  start_time: Instant,
  selection_rect: Option<(f64, f64, f64, f64)>,
  _screen_width: Option<u32>,
  _screen_height: Option<u32>,
  controls: Option<Arc<crate::state::RecordingControls>>,
  lang: String,
) -> Result<()> {
  let controls = controls.ok_or_else(|| anyhow::anyhow!("controls required for recording HUD"))?;
  let selection = selection_rect
    .ok_or_else(|| anyhow::anyhow!("A full-screen recording has no room for its toolbar"))?;
  linux::show(
    selection,
    start_time,
    controls,
    lang,
    crate::overlay::recording_bar::TimerTextStyle::Hms,
  )
  .await
}

/// The recording border and toolbar on macOS (`macos.rs`), around an area recording or on the
/// recorded display: the recording leaves Flinch's windows out, as Windows does.
#[cfg(target_os = "macos")]
pub async fn show_recording_hud(
  start_time: Instant,
  selection_rect: Option<(f64, f64, f64, f64)>,
  _screen_width: Option<u32>,
  _screen_height: Option<u32>,
  controls: Option<Arc<crate::state::RecordingControls>>,
  lang: String,
) -> Result<()> {
  let controls = controls.ok_or_else(|| anyhow::anyhow!("controls required for recording HUD"))?;
  macos::show(
    selection_rect,
    start_time,
    controls,
    lang,
    crate::overlay::recording_bar::TimerTextStyle::Hms,
  )
  .await
}

/// The same border and toolbar for a GIF recording of `selection` (left, top, right, bottom, in
/// desktop pixels), its timer counting toward `limit_secs` as the Windows GIF toolbar does.
#[cfg(not(windows))]
pub async fn show_gif_hud(
  selection: (f64, f64, f64, f64),
  start_time: Instant,
  controls: Arc<crate::state::RecordingControls>,
  lang: String,
  limit_secs: u32,
) -> Result<()> {
  let style = crate::overlay::recording_bar::TimerTextStyle::Gif { limit_secs };
  #[cfg(target_os = "linux")]
  return linux::show(selection, start_time, controls, lang, style).await;
  #[cfg(target_os = "macos")]
  macos::show(Some(selection), start_time, controls, lang, style).await
}

/// The recording area picker on Linux and macOS: the shared selection overlay over the frozen
/// screen, without the editor. macOS names the app under the area; Wayland exposes no window
/// list, so it stays unknown there.
#[cfg(not(windows))]
pub async fn show_area_recording_selection(
  width: u32,
  height: u32,
  rgba: Arc<Vec<u8>>,
  vd_offset_x: i32,
  vd_offset_y: i32,
  options: crate::overlay::SelectionOptions,
) -> Result<Option<AreaRecordingResult>> {
  let screenshot = crate::screenshot::ScreenshotData {
    width,
    height,
    rgba,
    format: "png".to_string(),
    quality: 100,
    vd_offset_x,
    vd_offset_y,
  };
  let picked =
    crate::overlay::selection_linux::show_recording_selection(screenshot, options).await?;
  Ok(picked.map(|selection| {
    let (x, y) = (
      selection.x as i32 + vd_offset_x,
      selection.y as i32 + vd_offset_y,
    );
    #[cfg(target_os = "linux")]
    let source_app = None;
    #[cfg(target_os = "macos")]
    let source_app = crate::commands::video::startup::detect_source_app_at_region(
      x,
      y,
      selection.width,
      selection.height,
    );
    AreaRecordingResult {
      x,
      y,
      width: selection.width,
      height: selection.height,
      screen_width: width,
      screen_height: height,
      source_app,
    }
  }))
}
