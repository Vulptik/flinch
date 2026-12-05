//! GIF recording on Linux: the area picker over the frozen screen, then the shared recorder with
//! GIF output. GNOME on Wayland lets no app keep a toolbar above other windows, so the tray, the
//! recording notice and the GIF shortcut stop, pause and resume it, as for video. It also stops
//! at the duration limit.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::session::{
  encode_gif_background, remaining_gif_ms, set_shared_gif_paused_state, shared_recording_elapsed,
  show_recording_failure, update_gif_session_state,
};
use super::{GifRecordingConfig, GifResult};
use crate::app::context::AppHandle;
use crate::capture_plan::{
  CaptureCoordinateSpace, SharedCapturePlanInput, SharedCapturePlanOptions,
  build_shared_capture_plan,
};
use crate::overlay::selection::Rect;

/// A control from the tray, the notice or the shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
  Stop,
  Pause,
  Resume,
}

/// The running GIF recording's controls, while one runs.
static CONTROLS: Mutex<Option<mpsc::UnboundedSender<Control>>> = Mutex::new(None);

fn send(control: Control) {
  let controls = CONTROLS
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  if let Some(controls) = controls.as_ref()
    && controls.send(control).is_err()
  {
    tracing::debug!(?control, "GIF recording already ended");
  }
}

pub fn stop_gif_recording() {
  send(Control::Stop);
}

pub fn pause_gif_recording() {
  send(Control::Pause);
}

pub fn resume_gif_recording() {
  send(Control::Resume);
}

/// Takes the controls for one recording and lets them go when it ends.
struct Controls(mpsc::UnboundedReceiver<Control>);
impl Controls {
  fn claim() -> Self {
    let (sender, receiver) = mpsc::unbounded_channel();
    *CONTROLS
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sender);
    Self(receiver)
  }
}
impl Drop for Controls {
  fn drop(&mut self) {
    *CONTROLS
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
  }
}

/// Runs a blocking recorder call off the async runtime.
async fn blocking<T: Send + 'static>(
  work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
  tokio::task::spawn_blocking(work)
    .await
    .map_err(|error| crate::commands::ipc_context("GIF recording worker failed", error))?
}

/// Picks an area, records it until stopped or out of time, and returns the GIF.
pub async fn show_gif_selection(
  width: u32,
  height: u32,
  rgba: Arc<Vec<u8>>,
  vd_offset_x: i32,
  vd_offset_y: i32,
  config: GifRecordingConfig,
) -> Result<Option<GifResult>> {
  let app = config.app_handle.clone();
  let screenshot = crate::screenshot::ScreenshotData {
    width,
    height,
    rgba,
    format: "png".to_string(),
    quality: 100,
    vd_offset_x,
    vd_offset_y,
  };
  let options = crate::overlay::SelectionOptions::for_app(&app);
  let Some(selection) =
    crate::overlay::selection_linux::show_recording_selection(screenshot, options).await?
  else {
    return Ok(None);
  };
  let selection_rect = Rect {
    x: f64::from(selection.x),
    y: f64::from(selection.y),
    w: f64::from(selection.width),
    h: f64::from(selection.height),
  };
  crate::last_region::remember(
    &app,
    crate::last_region::Region {
      x: vd_offset_x.saturating_add(selection_rect.x.round() as i32),
      y: vd_offset_y.saturating_add(selection_rect.y.round() as i32),
      width: selection_rect.w.round() as u32,
      height: selection_rect.h.round() as u32,
    },
  );
  // Capture Delay counts down once the area is picked, so recording starts when the user is ready.
  if !crate::capture_delay::wait(&app, crate::capture_delay::Trigger::Gif)
    .await
    .proceeds()
  {
    return Ok(None);
  }

  let capture_plan = build_shared_capture_plan(
    SharedCapturePlanInput {
      x: selection_rect.x as i32 + vd_offset_x,
      y: selection_rect.y as i32 + vd_offset_y,
      width: selection_rect.w as u32,
      height: selection_rect.h as u32,
      show_cursor: config.show_cursor,
      coordinate_space: CaptureCoordinateSpace::Physical,
    },
    SharedCapturePlanOptions::GIF,
    &crate::monitors::list_monitors(),
  );
  // Wayland names no window under the selection.
  let prepared = crate::commands::video::startup::prepare_gif_capture_plan(
    &app,
    capture_plan.capture_x,
    capture_plan.capture_y,
    capture_plan.capture_width,
    capture_plan.capture_height,
    config.fps,
    None,
  )
  .map_err(anyhow::Error::msg)?;

  let mut controls = Controls::claim();
  let started = {
    let app = app.clone();
    blocking(move || {
      crate::commands::video::startup::start_prepared_recording_blocking(&app, &prepared)
        .and_then(|_| shared_recording_elapsed(&app))
    })
    .await
  };
  let elapsed = match started {
    Ok(elapsed) => elapsed,
    Err(error) => {
      tracing::error!(%error, "GIF recording startup failed");
      show_recording_failure(&app);
      discard(&app, config.presentation_mode, false).await;
      return Ok(None);
    },
  };
  update_gif_session_state(&app, Some(false), false, config.presentation_mode);

  let limit = config.max_duration_secs;
  let deadline_after = |elapsed: Duration| {
    Instant::now() + Duration::from_millis(remaining_gif_ms(limit, elapsed).into())
  };
  // None while paused: the limit counts recorded time only.
  let mut deadline = Some(deadline_after(elapsed));
  loop {
    let control = tokio::select! {
      control = controls.0.recv() => control.unwrap_or(Control::Stop),
      () = sleep_until(deadline) => Control::Stop,
    };
    let pause = match control {
      Control::Stop => break,
      Control::Pause if deadline.is_some() => true,
      Control::Resume if deadline.is_none() => false,
      Control::Pause | Control::Resume => continue,
    };
    let toggled = {
      let app = app.clone();
      blocking(move || {
        set_shared_gif_paused_state(&app, pause).and_then(|_| shared_recording_elapsed(&app))
      })
      .await
    };
    match toggled {
      Ok(elapsed) => {
        update_gif_session_state(&app, Some(pause), false, config.presentation_mode);
        deadline = (!pause).then(|| deadline_after(elapsed));
      },
      Err(error) => {
        tracing::error!(%error, "GIF pause/resume failed");
        discard(&app, config.presentation_mode, true).await;
        return Ok(None);
      },
    }
  }
  drop(controls);

  let duration_seconds = shared_recording_elapsed(&app).unwrap_or_default().as_secs();
  update_gif_session_state(&app, None, true, config.presentation_mode);
  let (tx, rx) = std::sync::mpsc::channel();
  let processing_notice = crate::notifications::recording_processing(&app, true);
  let (output_width, output_height) = (capture_plan.output_width, capture_plan.output_height);
  let encode_app = app.clone();
  let fallback_tx = tx.clone();
  if let Err(error) = tokio::task::spawn_blocking(move || {
    encode_gif_background(
      encode_app,
      selection_rect,
      output_width,
      output_height,
      duration_seconds,
      tx,
      processing_notice,
    );
  })
  .await
  {
    tracing::error!(%error, "GIF finalization worker failed");
    show_recording_failure(&app);
    crate::overlay::channel::send_overlay_result("GIF encode", Some(fallback_tx), None);
  }
  crate::overlay::channel::recv_overlay_result("GIF encode", rx)
}

async fn sleep_until(deadline: Option<Instant>) {
  match deadline {
    Some(deadline) => tokio::time::sleep_until(deadline).await,
    None => std::future::pending().await,
  }
}

/// Ends a recording that failed before Stop: the recorder is stopped, its file removed and the
/// session cleared, as when the Windows overlay closes early.
async fn discard(
  app: &AppHandle,
  presentation_mode: crate::recording_visibility::RecordingPresentationMode,
  control_failed: bool,
) {
  let stopped = {
    let app = app.clone();
    blocking(move || crate::commands::video::stop::stop_video_recorder_blocking(&app)).await
  };
  match stopped {
    Ok(Some(output_path)) => {
      if let Err(error) = std::fs::remove_file(&output_path) {
        tracing::warn!(
          path = %output_path.display(),
          %error,
          "Failed to remove cancelled GIF artifact"
        );
      }
    },
    Ok(None) => {},
    Err(error) => tracing::warn!(%error, "Best-effort GIF recorder cleanup failed"),
  }
  update_gif_session_state(app, None, true, presentation_mode);
  if control_failed {
    show_recording_failure(app);
  }
  crate::screenshot::release_capture_idle_memory();
}
