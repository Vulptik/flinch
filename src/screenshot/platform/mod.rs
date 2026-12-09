// src/screenshot/platform/mod.rs

mod backend_kind;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as native;
#[cfg(target_os = "linux")]
pub(crate) use linux::file_uri_to_path;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(not(windows))]
mod stitch;
#[cfg(target_os = "linux")]
pub use linux::{compositor_capture_available, request_access};
#[cfg(target_os = "macos")]
pub(crate) use macos::image_rgba;
#[cfg(target_os = "macos")]
pub use macos::{active_window_app, snap_windows, window_app_at};
#[cfg(not(windows))]
pub use native::{
  CaptureBackendKind, capture_active_window_rgba, capture_virtual_desktop_rgba,
  clear_cached_screenshot_buffer, get_active_recording_backend, invalidate_stale_captures,
  release_capture_idle_memory, release_dxgi_idle_memory, return_screenshot_buffer,
  warm_up_desktop_duplication,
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
