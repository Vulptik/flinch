//! Linux screen capture. An X11 session (no Wayland compositor) reads the X screen directly
//! (`crate::x11`). Compositors that let clients copy their outputs (Sway and other wlroots
//! desktops, through `ext-image-copy-capture` or `wlr-screencopy`) are read directly, with no
//! dialog or file (`compositor.rs`), and so is KDE Plasma through KWin's screenshot interface
//! when Flinch's desktop entry lets it (`kwin.rs`). Elsewhere (GNOME, Flatpak) the XDG
//! Screenshot portal writes a PNG of the whole desktop, which is decoded and then deleted. Active
//! window capture is not ported yet and fails explicitly. The buffer and idle-memory hooks have
//! nothing to hold or release here, and no recording backend can be active.

use anyhow::{Context, Result, anyhow};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub use super::backend_kind::CaptureBackendKind;

mod compositor;
mod kwin;

/// Covers the one-time permission dialog the desktop may show on the first capture.
const PORTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// The Flatpak's one-time access request waits for the user to answer the desktop's dialog: a
/// request abandoned earlier would still save its screenshot once allowed, with no one to delete it.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(300);

/// The whole desktop as one RGBA image in physical pixels, with its top-left corner's desktop
/// position (the portal's image always starts at (0, 0)).
pub fn capture_virtual_desktop_rgba() -> Result<(i32, i32, u32, u32, Vec<u8>)> {
  let started = Instant::now();
  // X11 has no portal or compositor to ask, so a failure here is the capture's own failure.
  if crate::x11::session() && !crate::app::desktop_entry::sandboxed() {
    let (width, height, rgba) = crate::x11::capture_screen()
      .map_err(|error| anyhow!(error))
      .context("Cannot capture the X11 screen")?;
    tracing::debug!(
      total_ms = started.elapsed().as_millis(),
      width,
      height,
      "X11 capture finished"
    );
    return Ok((0, 0, width, height, rgba));
  }
  if let Some(desktop) = direct_capture() {
    tracing::debug!(
      total_ms = started.elapsed().as_millis(),
      "Compositor capture finished"
    );
    return Ok(desktop);
  }
  let path = portal_file(PORTAL_TIMEOUT)?;
  let portal_ms = started.elapsed().as_millis();

  let decoded = image::open(&path);
  // The portal leaves its file in the user's folders; it is never the user's own capture.
  if let Err(error) = std::fs::remove_file(&path) {
    tracing::warn!(path = %path.display(), %error, "Cannot delete the screenshot portal file");
  }
  let image = decoded
    .with_context(|| format!("Cannot read the screenshot portal image {}", path.display()))?
    .into_rgba8();
  let (width, height) = image.dimensions();
  // The overlay lays the image over the monitors in Flinch's desktop space; a portal that lays
  // out mixed scales differently would misplace it, so the mismatch is logged.
  let monitors = crate::monitors::list_monitors();
  let edges = monitors.iter().fold(
    (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
    |(left, top, right, bottom), monitor| {
      (
        left.min(monitor.x),
        top.min(monitor.y),
        right.max(monitor.x + monitor.width as i32),
        bottom.max(monitor.y + monitor.height as i32),
      )
    },
  );
  let desktop = (edges.2 - edges.0, edges.3 - edges.1);
  if !monitors.is_empty() && desktop != (width as i32, height as i32) {
    tracing::warn!(
      width,
      height,
      desktop_width = desktop.0,
      desktop_height = desktop.1,
      "The screenshot portal's image does not match the monitor layout"
    );
  }
  tracing::debug!(
    portal_ms,
    total_ms = started.elapsed().as_millis(),
    width,
    height,
    "Screenshot portal capture finished"
  );
  Ok((0, 0, width, height, image.into_raw()))
}

/// The desktop straight from the compositor, or `None` when the portal has to take it; a failed
/// copy is logged and left to the portal too.
fn direct_capture() -> Option<super::stitch::Desktop> {
  type Route = fn() -> Result<Option<super::stitch::Desktop>>;
  let routes: [(&str, Route); 2] = [("Compositor", compositor::capture), ("KWin", kwin::capture)];
  routes.into_iter().find_map(|(route, capture)| match capture() {
    Ok(desktop) => desktop,
    Err(error) => {
      tracing::warn!(route, error = %format!("{error:#}"), "Screen copy failed; asking the portal");
      None
    },
  })
}

/// Whether captures come straight from the display server, with no portal permission to ask for.
/// X11 always lets Flinch read the screen; on KDE only a screenshot shows whether KWin does.
pub fn compositor_capture_available() -> bool {
  (crate::x11::session() && !crate::app::desktop_entry::sandboxed())
    || compositor::available()
    || kwin::capture().is_ok_and(|desktop| desktop.is_some())
}

/// Asks once for screenshot access, inside Flatpak, and deletes the screenshot that proves it.
pub fn request_access() -> Result<()> {
  let path = portal_file(ACCESS_TIMEOUT)?;
  std::fs::remove_file(&path).with_context(|| {
    format!(
      "Cannot delete the screenshot portal file {}",
      path.display()
    )
  })
}

/// The portal's screenshot file.
fn portal_file(timeout: Duration) -> Result<PathBuf> {
  on_own_runtime("flinch-portal-screenshot", move || {
    request_screenshot(timeout)
  })
}

/// Runs a D-Bus exchange to its end. Callers are synchronous and may run on a runtime worker, so
/// the exchange gets its own thread and single-threaded runtime instead of blocking inside the
/// caller's runtime.
fn on_own_runtime<T, F>(name: &str, start: impl FnOnce() -> F + Send + 'static) -> Result<T>
where
  T: Send + 'static,
  F: std::future::Future<Output = Result<T>>,
{
  std::thread::Builder::new()
    .name(name.into())
    .spawn(move || -> Result<T> {
      tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Cannot start the screenshot runtime")?
        .block_on(start())
    })
    .context("Cannot start the screenshot thread")?
    .join()
    .map_err(|_| anyhow!("The screenshot thread panicked"))?
}

async fn request_screenshot(timeout: Duration) -> Result<PathBuf> {
  use ashpd::desktop::ResponseError;
  use ashpd::desktop::screenshot::Screenshot;

  let response = tokio::time::timeout(timeout, async {
    // A private connection per capture: ashpd's shared one would belong to the first capture's
    // runtime, which is gone by the second capture, so its answer would never arrive.
    let connection = crate::app::desktop_entry::portal_connection().await?;
    Screenshot::request()
      .interactive(false)
      .modal(false)
      .connection(Some(connection))
      .send()
      .await?
      .response()
  })
  .await
  .map_err(|_| anyhow!("The screenshot portal did not answer in time"))?;
  let screenshot = match response {
    Ok(screenshot) => screenshot,
    Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
      return Err(anyhow!("Screen capture permission was denied"));
    },
    Err(error) => return Err(anyhow::Error::new(error).context("The screenshot portal failed")),
  };
  let uri = screenshot.uri().as_str();
  file_uri_to_path(uri).ok_or_else(|| anyhow!("The screenshot portal returned {uri}, not a file"))
}

/// `file:///home/a%20b/x.png` (or `file://host/...`) to `/home/a b/x.png`.
pub(crate) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
  use std::os::unix::ffi::OsStringExt;

  let rest = uri.strip_prefix("file://")?;
  let path = &rest[rest.find('/')?..];
  let bytes = path.as_bytes();
  let mut decoded = Vec::with_capacity(bytes.len());
  let mut index = 0;
  while index < bytes.len() {
    if bytes[index] == b'%' {
      let hex = bytes.get(index + 1..index + 3)?;
      let hex = std::str::from_utf8(hex).ok()?;
      decoded.push(u8::from_str_radix(hex, 16).ok()?);
      index += 3;
    } else {
      decoded.push(bytes[index]);
      index += 1;
    }
  }
  Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
}

pub fn capture_active_window_rgba() -> Result<(u32, u32, Vec<u8>)> {
  Err(crate::unsupported::unsupported("Active window capture"))
}

/// No buffer pool exists on Linux; the buffer is simply dropped.
pub fn return_screenshot_buffer(buffer: Vec<u8>) {
  drop(buffer);
}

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
  use super::file_uri_to_path;
  use std::path::PathBuf;

  /// The real portal on a live desktop session: a whole-desktop image with real content.
  #[test]
  #[ignore = "captures the real desktop through the screenshot portal (Linux desktop session)"]
  fn the_portal_captures_the_whole_desktop() {
    let (x, y, width, height, rgba) = super::capture_virtual_desktop_rgba().unwrap();
    assert_eq!((x, y), (0, 0));
    assert!(width > 0 && height > 0);
    assert_eq!(rgba.len(), width as usize * height as usize * 4);
    let first = &rgba[..4];
    assert!(
      rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel.as_slice() != first),
      "a desktop is never one flat colour"
    );
  }

  #[test]
  fn portal_file_uris_become_paths() {
    assert_eq!(
      file_uri_to_path("file:///home/a%20b/Screenshot.png"),
      Some(PathBuf::from("/home/a b/Screenshot.png"))
    );
    assert_eq!(
      file_uri_to_path("file://localhost/tmp/x.png"),
      Some(PathBuf::from("/tmp/x.png"))
    );
    assert_eq!(file_uri_to_path("https://example.com/x.png"), None);
    assert_eq!(file_uri_to_path("file:///tmp/bad%2"), None);
    assert_eq!(file_uri_to_path("file:///tmp/bad%zz"), None);
  }
}
