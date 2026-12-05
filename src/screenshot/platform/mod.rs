// src/screenshot/platform/mod.rs

mod backend_kind;
#[cfg(not(windows))]
mod linux;
#[cfg(not(windows))]
pub(crate) use linux::file_uri_to_path;
#[cfg(not(windows))]
pub use linux::{
  CaptureBackendKind, capture_active_window_rgba, capture_virtual_desktop_rgba,
  clear_cached_screenshot_buffer, compositor_capture_available, get_active_recording_backend,
  invalidate_stale_captures, release_capture_idle_memory, release_dxgi_idle_memory, request_access,
  return_screenshot_buffer, warm_up_desktop_duplication,
};
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub use windows::{
  // Capture backend conflict tracking and video/GIF fallbacks
  CaptureBackendKind,
  capture_active_window_rgba,
  capture_virtual_desktop_rgba,
  clear_cached_screenshot_buffer,
  get_active_recording_backend,
  invalidate_stale_captures,
  release_capture_idle_memory,
  release_dxgi_idle_memory,
  return_screenshot_buffer,
  warm_up_desktop_duplication,
};

use thiserror::Error;

#[derive(Error, Debug)]
pub enum CaptureError {
  #[error("Platform not supported")]
  UnsupportedPlatform,
}
