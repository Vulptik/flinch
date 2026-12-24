//! Dragging a capture out of the History window into another app, as its file. Slint has no drag
//! source of its own, so each system's own drag runs once a tile is dragged far enough: the Shell's
//! on Windows, AppKit's on macOS, the data device's on Wayland and XDND on X11. Only a copy is ever
//! offered, so no target can move the capture out of its folder.
//!
//! Everything here runs on the UI thread (X11's drag polls on a worker), and every drag that
//! starts ends in `recent_window::drag_ended`.

use flinch_settings::slint;
use flinch_settings::ui::RecentCapturesWindow;
use std::path::Path;

#[cfg(target_os = "macos")]
#[path = "drag_out/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "drag_out/windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "drag_out/wayland.rs"]
mod wayland;
#[cfg(target_os = "linux")]
#[path = "drag_out/x11.rs"]
mod x11;

/// The dragged picture beside the pointer: straight RGBA, in physical pixels.
pub(super) struct Picture {
  pub(super) rgba: Vec<u8>,
  pub(super) width: u32,
  pub(super) height: u32,
}

/// The dragged picture's width in logical pixels, somewhat smaller than the tile it leaves.
const PICTURE_WIDTH: f32 = 80.0;

impl Picture {
  /// A smaller copy of a tile's preview for a window at `scale`. Without one the drag goes on
  /// without a picture. The size comes from the scale and not the preview, which can be cut before
  /// a Wayland window knows its scale.
  pub(super) fn of(preview: &slint::Image, scale: f32) -> Option<Self> {
    let pixels = preview.to_rgba8()?;
    let size = (pixels.width(), pixels.height());
    if size.0 == 0 || size.1 == 0 {
      return None;
    }
    let ratio = PICTURE_WIDTH * scale.max(1.0) / size.0 as f32;
    let side = |length: u32| ((length as f32 * ratio).round() as u32).max(1);
    let (width, height) = (side(size.0), side(size.1));
    match crate::thumbnails::shrink(pixels.as_bytes(), size, (width, height)) {
      Ok(rgba) => Some(Self {
        rgba,
        width,
        height,
      }),
      Err(error) => {
        tracing::debug!(%error, "Dragging without a picture");
        None
      },
    }
  }

  /// The pixels as BGRA with premultiplied alpha, as Windows and Wayland draw them.
  #[cfg(any(windows, target_os = "linux"))]
  fn premultiplied_bgra(&self) -> Vec<u8> {
    let mut pixels = self.rgba.clone();
    for pixel in pixels.as_chunks_mut::<4>().0 {
      let alpha = u16::from(pixel[3]);
      let scaled = |channel: u8| ((u16::from(channel) * alpha + 127) / 255) as u8;
      *pixel = [
        scaled(pixel[2]),
        scaled(pixel[1]),
        scaled(pixel[0]),
        pixel[3],
      ];
    }
    pixels
  }
}

/// Drags the file at `path` out of `window`, whose left button is held.
pub(super) fn start(
  window: &RecentCapturesWindow,
  path: &Path,
  picture: Option<Picture>,
) -> Result<(), String> {
  #[cfg(not(target_os = "linux"))]
  return platform::start(window, path, picture);
  #[cfg(target_os = "linux")]
  if crate::x11::session() {
    x11::start(window, path)
  } else {
    wayland::start(window, path, picture)
  }
}

/// The window is open: Wayland's drag needs to have seen the press that starts it.
pub(super) fn attach(window: &RecentCapturesWindow) {
  #[cfg(target_os = "linux")]
  if !crate::x11::session() {
    wayland::attach(window);
  }
  #[cfg(not(target_os = "linux"))]
  let _ = window;
}

/// The window closed; a drag still under way is cancelled.
pub(super) fn detach() {
  #[cfg(target_os = "linux")]
  {
    x11::cancel();
    wayland::detach();
  }
}

/// Esc: only X11's drag leaves the keyboard to the window; elsewhere the system cancels its own.
pub(super) fn cancel() {
  #[cfg(target_os = "linux")]
  x11::cancel();
}

/// The system took the pointer for its drag, so the window never sees the button go up.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn release_pointer(window: &RecentCapturesWindow) {
  use slint::ComponentHandle;
  window
    .window()
    .dispatch_event(slint::platform::WindowEvent::PointerExited);
}

/// The dragged file as `text/uri-list`, which every Linux app reads.
#[cfg(target_os = "linux")]
fn uri_list(path: &Path) -> Result<String, String> {
  crate::app::platform::file_uri(path)
    .map(|uri| format!("{uri}\r\n"))
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_dragged_picture_is_a_smaller_copy_of_the_preview() {
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(200, 100);
    for pixel in pixels.make_mut_slice() {
      *pixel = slint::Rgba8Pixel::new(200, 100, 50, 128);
    }
    let preview = slint::Image::from_rgba8(pixels);
    let picture = Picture::of(&preview, 2.0).unwrap();
    assert_eq!((picture.width, picture.height), (160, 80));
    let picture = Picture::of(&preview, 1.0).unwrap();
    assert_eq!((picture.width, picture.height), (80, 40));
    assert_eq!(picture.rgba.len(), 80 * 40 * 4);
    #[cfg(any(windows, target_os = "linux"))]
    assert_eq!(picture.premultiplied_bgra()[..4], [25, 50, 100, 128]);
    assert!(Picture::of(&slint::Image::default(), 1.0).is_none());
  }
}
