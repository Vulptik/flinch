//! GIF recording glue shared by every platform's front-end: the recording session the tray and
//! shortcuts see, pause and resume, the duration limit, stopping into a GIF and failure notices.
//! The recording itself is the shared video recorder with GIF output.
use std::time::{Duration, Instant};

use super::GifResult;
use crate::overlay::selection::Rect;

pub(super) fn update_gif_session_state(
  app: &crate::app::context::AppHandle,
  paused: Option<bool>,
  clear: bool,
  presentation_mode: crate::recording_visibility::RecordingPresentationMode,
) {
  if clear {
    crate::commands::clear_recording_session(app);
    return;
  }

  if crate::commands::current_recording_session(app).is_none() {
    crate::commands::set_recording_session(
      app,
      crate::commands::ActiveRecordingKind::Gif,
      presentation_mode,
    );
  }

  if let Some(paused) = paused {
    crate::commands::set_recording_session_paused(app, paused);
  }
}

pub(super) fn shared_recording_elapsed(
  app: &crate::app::context::AppHandle,
) -> Result<Duration, String> {
  let state = app.state::<crate::commands::VideoRecorderState>();
  let mut recorder = state
    .0
    .lock()
    .map_err(|error| crate::commands::ipc_display_context("GIF recorder lock poisoned", error))?;
  Ok(recorder.get_elapsed_time())
}

pub(super) fn remaining_gif_ms(limit_secs: u32, elapsed: Duration) -> u32 {
  (u128::from(limit_secs) * 1000)
    .saturating_sub(elapsed.as_millis())
    .clamp(1, u128::from(u32::MAX)) as u32
}

pub(super) fn show_recording_failure(app: &crate::app::context::AppHandle) {
  let lang = crate::i18n::get_lang(app);
  match crate::i18n::native_settings(&lang, "recording_gif_failed") {
    Ok(title) => crate::notifications::show_error(
      app,
      &title,
      crate::commands::video::stop::recording_failure_body(app),
    ),
    Err(error) => tracing::error!(%error, "GIF failure notification localization failed"),
  }
}

pub(super) fn encode_gif_background(
  app: crate::app::context::AppHandle,
  selection_rect: Rect,
  output_width: u32,
  output_height: u32,
  duration_seconds: u64,
  tx: std::sync::mpsc::Sender<Option<GifResult>>,
  processing_notice: Option<crate::notifications::ProcessingNotice>,
) {
  let stop_started = Instant::now();
  let stopped = stop_shared_gif_recording_blocking(&app);
  drop(processing_notice);
  let result = match stopped {
    Ok(output_path) => {
      crate::commands::log_speed_snapshot("gif.capture.stop_controller", stop_started.elapsed());
      crate::screenshot::release_capture_idle_memory();
      crate::commands::log_speed_snapshot("gif.encode.finalize", stop_started.elapsed());
      tracing::info!(
        operation = "gif_encode_bg",
        path = %output_path.display(),
        "GIF encoding complete"
      );
      let (width, height) = (
        output_width.max(selection_rect.w as u32),
        output_height.max(selection_rect.h as u32),
      );
      // The compositor may scale the screen into the stream, so the file names the real size.
      #[cfg(target_os = "linux")]
      let (width, height) = encoded_size(&output_path).unwrap_or((width, height));
      Some(GifResult {
        path: output_path,
        width,
        height,
        duration_seconds,
      })
    },
    Err(error) => {
      crate::commands::log_speed_snapshot("gif.capture.stop_controller", stop_started.elapsed());
      tracing::error!(
        operation = "gif_encode_bg",
        error = %error,
        error_chain = %format!("{error:#}"),
        "Failed to stop GIF capture"
      );
      show_recording_failure(&app);
      None
    },
  };

  crate::overlay::channel::send_overlay_result("GIF encode", Some(tx), result);
}

pub(super) fn set_shared_gif_paused_state(
  app: &crate::app::context::AppHandle,
  pause: bool,
) -> Result<(), String> {
  let recorder_state = app.state::<crate::commands::VideoRecorderState>();
  let mut recorder = recorder_state
    .inner()
    .0
    .lock()
    .map_err(|e| crate::commands::ipc_display_context("Video recorder state poisoned", e))?;

  let result = if pause {
    recorder.pause_recording()
  } else {
    recorder.resume_recording()
  };
  result.map_err(|e| crate::commands::ipc_context("Failed to update GIF recording pause state", e))
}

pub(super) fn stop_shared_gif_recording_blocking(
  app: &crate::app::context::AppHandle,
) -> Result<std::path::PathBuf, String> {
  crate::commands::video::stop::stop_video_recorder_blocking(app)?
    .ok_or_else(|| "GIF recorder was already idle during stop".to_string())
}

/// A GIF's picture size, from its header.
#[cfg(target_os = "linux")]
fn encoded_size(path: &std::path::Path) -> Option<(u32, u32)> {
  use std::io::Read;
  let mut header = [0u8; 10];
  std::fs::File::open(path)
    .ok()?
    .read_exact(&mut header)
    .ok()?;
  if !header.starts_with(b"GIF8") {
    return None;
  }
  let side = |low: u8, high: u8| u32::from(u16::from_le_bytes([low, high]));
  Some((side(header[6], header[7]), side(header[8], header[9])))
}

#[cfg(all(test, target_os = "linux"))]
mod size_tests {
  #[test]
  fn the_encoded_size_is_read_from_the_gif_header() {
    let folder = tempfile::tempdir().expect("temp dir");
    let gif = folder.path().join("a.gif");
    std::fs::write(&gif, b"GIF89a\x00\x0a\xa0\x05\xf0\x00\x00;").expect("gif");
    assert_eq!(super::encoded_size(&gif), Some((2560, 1440)));
    let other = folder.path().join("b.gif");
    std::fs::write(&other, b"PNG").expect("short file");
    assert_eq!(super::encoded_size(&other), None);
    assert_eq!(
      super::encoded_size(&folder.path().join("missing.gif")),
      None
    );
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn gif_deadline_uses_recorded_time_and_saturates_expired_limits() {
    assert_eq!(remaining_gif_ms(15, Duration::from_millis(1200)), 13800);
    assert_eq!(remaining_gif_ms(15, Duration::from_secs(20)), 1);
    assert_eq!(remaining_gif_ms(0, Duration::ZERO), 1);
    assert_eq!(remaining_gif_ms(u32::MAX, Duration::ZERO), u32::MAX);
  }

  #[test]
  fn idle_gif_controls_report_failure_without_starting_capture_or_returning_output() {
    let directory = tempfile::tempdir().expect("isolated services");
    let app = crate::app::context::AppHandle::isolated(
      crate::config::Config::default(),
      directory.path().into(),
    );
    assert_eq!(
      shared_recording_elapsed(&app).expect("idle elapsed"),
      Duration::ZERO
    );
    for pause in [true, false] {
      let error =
        set_shared_gif_paused_state(&app, pause).expect_err("idle pause/resume must fail");
      assert!(error.contains("Failed to update GIF recording pause state"));
    }
    assert_eq!(
      stop_shared_gif_recording_blocking(&app).unwrap_err(),
      "GIF recorder was already idle during stop"
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
  }
}
