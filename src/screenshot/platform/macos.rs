//! macOS screen capture through ScreenCaptureKit: each display is copied at its own pixels in sRGB
//! and the copies are placed on Flinch's desktop (`super::stitch`). Capturing needs the Screen
//! Recording permission; without it the first refused capture of a launch opens the permission's
//! pane in System Settings (with macOS's own prompt the first time ever) and fails with an
//! explanation. Active window capture cuts the active window (`window`) from a desktop capture.
//! The buffer and idle-memory hooks have nothing to hold or release here, and no recording backend
//! can be active.

use super::stitch::{Desktop, Shot, place, stitch};
use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
  CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
  CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess, kCGColorSpaceSRGB,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
  SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

mod window;

pub use super::backend_kind::CaptureBackendKind;

/// ScreenCaptureKit answers in well under a second; one that has not answered by then will not.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The whole desktop as one RGBA image in physical pixels, with its top-left corner's desktop
/// position.
pub fn capture_virtual_desktop_rgba() -> Result<(i32, i32, u32, u32, Vec<u8>)> {
  let started = Instant::now();
  ensure_access()?;
  let sizes = crate::monitors::display_sizes().map_err(|error| anyhow!(error))?;
  let shots = display_shots(sizes)?;
  let desktop: Desktop = stitch(place(shots)?);
  tracing::debug!(
    total_ms = started.elapsed().as_millis(),
    width = desktop.2,
    height = desktop.3,
    "ScreenCaptureKit capture finished"
  );
  Ok(desktop)
}

/// Without the Screen Recording permission ScreenCaptureKit only sees the desktop wallpaper, so
/// the capture stops here. macOS shows its own prompt only the first time an app asks, so the
/// first refused capture of each launch also opens the permission's pane in System Settings.
fn ensure_access() -> Result<()> {
  static PANE_OPENED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
  if CGPreflightScreenCaptureAccess() {
    return Ok(());
  }
  // Also lists Flinch in the pane, so it can be switched on there.
  CGRequestScreenCaptureAccess();
  if !PANE_OPENED.swap(true, std::sync::atomic::Ordering::Relaxed)
    && let Err(error) = crate::app::platform::open_screen_recording_settings()
  {
    tracing::warn!(error = %format!("{error:#}"), "Cannot open the Screen Recording settings");
  }
  bail!(
    "Flinch needs the Screen Recording permission: allow Flinch in System Settings > Privacy & \
     Security > Screen & System Audio Recording, then capture again"
  )
}

/// One copy per display, each named by its display ID for `place` and sized to the display's own
/// pixels (`sizes`, by display ID); displays ScreenCaptureKit does not offer are left out.
fn display_shots(sizes: Vec<crate::monitors::DisplaySize>) -> Result<Vec<(Option<String>, Shot)>> {
  let deadline = Instant::now() + TIMEOUT;
  let (started, starts) = channel::<Result<usize>>();
  let (copied, copies) = channel::<(u32, Result<CFRetained<CGImage>>)>();
  let handler = RcBlock::new(
    move |content: *mut SCShareableContent, error: *mut NSError| {
      // SAFETY: ScreenCaptureKit passes a valid content object or null, retained for the call.
      let content = unsafe { Retained::retain(content) };
      let _ = started.send(match content {
        Some(content) => Ok(start_copies(&content, &sizes, &copied)),
        None => Err(failure("ScreenCaptureKit cannot list the displays", error)),
      });
    },
  );
  // SAFETY: the handler matches the completion handler's signature and owns everything it uses.
  unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
  let count = wait(&starts, deadline)??;
  if count == 0 {
    bail!("ScreenCaptureKit offers none of the displays");
  }
  (0..count)
    .map(|_| {
      let (id, image) = wait(&copies, deadline)?;
      let image = image.with_context(|| format!("Cannot copy display {id}"))?;
      Ok((Some(id.to_string()), rgba(&image)?))
    })
    .collect()
}

/// Starts a copy of every display in `sizes` that `content` offers; each answers on `copied`.
fn start_copies(
  content: &SCShareableContent,
  sizes: &[crate::monitors::DisplaySize],
  copied: &Sender<(u32, Result<CFRetained<CGImage>>)>,
) -> usize {
  let none = NSArray::new();
  // SAFETY: `content` is a valid snapshot for the duration of the call.
  let displays = unsafe { content.displays() };
  let mut count = 0;
  for display in displays.iter() {
    // SAFETY: plain property read on a valid display.
    let id = unsafe { display.displayID() };
    let Some((_, (width, height))) = sizes.iter().find(|(wanted, _)| *wanted == id) else {
      continue;
    };
    // SAFETY: a new filter and configuration from a valid display, set before use.
    let (filter, configuration) = unsafe {
      let filter = SCContentFilter::initWithDisplay_excludingWindows(
        SCContentFilter::alloc(),
        &display,
        &none,
      );
      let configuration = SCStreamConfiguration::new();
      configuration.setWidth(*width as usize);
      configuration.setHeight(*height as usize);
      configuration.setShowsCursor(false);
      configuration.setColorSpaceName(kCGColorSpaceSRGB);
      (filter, configuration)
    };
    let copied = copied.clone();
    let handler = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
      // SAFETY: ScreenCaptureKit passes a valid image or null, retained for the call.
      let image = std::ptr::NonNull::new(image).map(|image| unsafe { CFRetained::retain(image) });
      let _ = copied.send((
        id,
        image.ok_or_else(|| failure("ScreenCaptureKit returned no image", error)),
      ));
    });
    // SAFETY: the filter and configuration are valid, and the handler owns what it uses.
    unsafe {
      SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
        &filter,
        &configuration,
        Some(&handler),
      );
    }
    count += 1;
  }
  count
}

/// The next answer on `answers`, or an error once `deadline` passes.
fn wait<T>(answers: &Receiver<T>, deadline: Instant) -> Result<T> {
  answers
    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    .map_err(|_| anyhow!("ScreenCaptureKit did not answer in time"))
}

/// `context` with the error ScreenCaptureKit gave, if any.
fn failure(context: &str, error: *mut NSError) -> anyhow::Error {
  // SAFETY: ScreenCaptureKit passes a valid error or null, retained for the call.
  match unsafe { Retained::retain(error) } {
    Some(error) => anyhow!("{context}: {}", error.localizedDescription()),
    None => anyhow!("{context}"),
  }
}

/// `image`'s size and pixels as opaque RGBA in sRGB, for thumbnails of video frames.
pub(crate) fn image_rgba(image: &CGImage) -> Result<(u32, u32, Vec<u8>)> {
  rgba(image).map(|shot| (shot.width, shot.height, shot.rgba))
}

/// `image`'s pixels as opaque RGBA in sRGB, top row first.
fn rgba(image: &CGImage) -> Result<Shot> {
  let (width, height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
  if width == 0 || height == 0 {
    bail!("ScreenCaptureKit returned an empty image");
  }
  let line = width
    .checked_mul(4)
    .context("The screen image is too wide")?;
  let mut rgba = vec![
    0u8;
    line
      .checked_mul(height)
      .context("The screen image is too large")?
  ];
  // SAFETY: a constant CoreGraphics colour space name.
  let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
    .context("CoreGraphics has no sRGB colour space")?;
  // SAFETY: `rgba` holds `height` rows of `line` bytes and outlives the context, which is dropped
  // at the end of this block.
  unsafe {
    let context = CGBitmapContextCreate(
      rgba.as_mut_ptr().cast(),
      width,
      height,
      8,
      line,
      Some(&space),
      CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
    )
    .context("CoreGraphics cannot create a bitmap for the screen image")?;
    CGContext::draw_image(
      Some(&context),
      CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
      ),
      Some(image),
    );
  }
  for pixel in rgba.as_chunks_mut::<4>().0 {
    pixel[3] = 255;
  }
  Ok(Shot {
    width: u32::try_from(width).context("The screen image is too wide")?,
    height: u32::try_from(height).context("The screen image is too tall")?,
    rgba,
  })
}

/// The active window (`window`) as it is on screen, cut from a desktop capture; with no usable
/// window, the primary display.
pub fn capture_active_window_rgba() -> Result<(u32, u32, Vec<u8>)> {
  let active = window::active();
  let desktop = capture_virtual_desktop_rgba()?;
  let scale = crate::monitors::current_scale().map_err(|error| anyhow!(error))?;
  if let Some(cropped) = active
    .as_ref()
    .and_then(|active| window::crop(&desktop, window::edges(active, scale)))
  {
    return Ok(cropped);
  }
  tracing::warn!("No usable active window; capturing the primary display");
  let primary = crate::monitors::get_primary_monitor().context("No primary display")?;
  let edges = (
    primary.x,
    primary.y,
    primary.x.saturating_add_unsigned(primary.width),
    primary.y.saturating_add_unsigned(primary.height),
  );
  window::crop(&desktop, edges).context("The primary display is not on the captured desktop")
}

/// The windows a selection snaps to, front to back in the desktop space; none when the displays
/// cannot be read.
pub fn snap_windows() -> Vec<crate::overlay::core::window_snapshot::DetectedWindow> {
  match crate::monitors::current_scale() {
    Ok(scale) => window::snap_targets(scale),
    Err(error) => {
      tracing::warn!(%error, "Selections cannot snap to windows");
      Vec::new()
    },
  }
}

/// The app of the window under `(x, y)` in the desktop space, for naming a recording.
pub fn window_app_at(x: i32, y: i32) -> Option<String> {
  let scale = crate::monitors::current_scale().ok()?;
  window::app_at(f64::from(x) / scale, f64::from(y) / scale)
}

/// The name of the app whose window Active Window capture takes.
pub fn active_window_app() -> Option<String> {
  window::active()?.owner
}

/// Captures are not pooled: the buffer is simply freed.
pub fn return_screenshot_buffer(buffer: Vec<u8>) {
  drop(buffer);
}

/// Nothing is cached, held or warmed up between captures.
pub fn clear_cached_screenshot_buffer() {}
pub fn get_active_recording_backend() -> Option<CaptureBackendKind> {
  None
}
pub fn invalidate_stale_captures() {}
pub fn release_capture_idle_memory() {}
pub fn release_dxgi_idle_memory() {}
pub fn warm_up_desktop_duplication() {}

#[cfg(test)]
mod tests {
  /// The real desktop: run from a terminal that has the Screen Recording permission.
  #[test]
  #[ignore = "captures the real desktop (macOS, with the Screen Recording permission)"]
  fn captures_the_whole_desktop() {
    let (_, _, width, height, rgba) = super::capture_virtual_desktop_rgba().unwrap();
    assert!(width > 0 && height > 0);
    assert_eq!(rgba.len(), width as usize * height as usize * 4);
    let first = &rgba[..4];
    assert!(
      rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel.as_slice() != first)
    );
  }
}
