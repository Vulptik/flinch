//! What a pin holds and the menu commands that act on its screenshot, shared by the Windows, Linux
//! and macOS pin windows.

use std::sync::Arc;

use crate::app::context::AppHandle;

/// More would only stack screenshots nobody can see; each also holds its image in memory.
pub(crate) const MAX_PINS: usize = 20;

/// A screenshot to pin, straight RGBA.
pub(crate) struct PinImage {
  pub(crate) rgba: Arc<Vec<u8>>,
  pub(crate) width: u32,
  pub(crate) height: u32,
}

/// Where a Windows or macOS pin opens; Wayland lets the desktop place every window.
#[cfg(any(windows, target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
  /// The image's top-left in virtual-screen pixels, where it was selected.
  At(i32, i32),
  /// Centered on the pointer's monitor, for a pin opened from a file.
  Centered,
}

pub(super) fn report(app: &AppHandle, body_key: &str) {
  let title = crate::i18n::tray(&crate::i18n::get_lang(app)).pin;
  crate::notifications::show_error(app, title, body_key);
}

/// Copies the pinned screenshot; a failure is reported to the user.
pub(super) fn copy(app: &AppHandle, image: &PinImage) -> tokio::task::JoinHandle<()> {
  let (app, rgba, width, height) = (
    app.clone(),
    Arc::clone(&image.rgba),
    image.width,
    image.height,
  );
  crate::app::runtime::spawn(async move {
    if let Err(error) =
      crate::commands::clipboard::copy_rgba_to_clipboard_with_retry(&app, width, height, rgba).await
    {
      tracing::error!(%error, "Cannot copy the pinned screenshot");
      report(&app, "notification_error_pin_copy");
    }
  })
}

/// Saves the pin like a screenshot: into the screenshots folder, copied, notified and listed.
pub(super) fn save(app: &AppHandle, image: &PinImage) -> tokio::task::JoinHandle<()> {
  let (app, rgba, width, height) = (
    app.clone(),
    Arc::clone(&image.rgba),
    image.width,
    image.height,
  );
  crate::app::runtime::spawn(async move {
    let config = crate::config::Config::current(&app);
    let folder = config.resolve_capture_path(crate::config::CaptureType::Screenshot);
    let format = config.screenshot_format.as_str().to_string();
    let extension = match format.as_str() {
      "jpg" | "jpeg" => "jpg",
      "webp" => "webp",
      _ => "png",
    };
    let name = crate::filename::render_template(
      config.effective_filename_template(),
      &crate::filename::FilenameContext {
        capture_type: "screenshot",
        app_name: None,
        now: chrono::Local::now(),
      },
    );
    let result = crate::screenshot::CaptureResult {
      path: folder.join(format!("{name}.{extension}")),
      width,
      height,
      rgba: rgba.as_ref().clone(),
      format,
      quality: config.screenshot_quality,
      source_app: None,
      pin: None,
      text_scale: 1.0,
    };
    if let Err(error) = crate::commands::screenshot::post_capture::handle_capture_result(
      &app, result, &config, "pin_save",
    )
    .await
    {
      tracing::error!(%error, "Cannot save the pinned screenshot");
    }
  })
}
