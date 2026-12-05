//! Shared native overlay palette. RGB here; convert only at the GDI/BGRA boundary.
pub use super::palette::*;
use windows::Win32::Foundation::COLORREF;

pub const fn colorref(rgb: [u8; 3]) -> COLORREF {
  COLORREF(rgb[0] as u32 | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16))
}

/// Read actual native panel pixels once per overlay thread, without capturing desktop content.
#[cfg(debug_assertions)]
pub fn debug_sample_surface(dc: windows::Win32::Graphics::Gdi::HDC, toolbar: bool, x: i32, y: i32) {
  thread_local! { static SAMPLED: std::cell::Cell<u8> = const { std::cell::Cell::new(0) }; }
  let bit = if toolbar { 2 } else { 1 };
  if SAMPLED.with(|value| value.get() & bit != 0) {
    return;
  }
  // SAFETY: caller supplies the live rendering DC owned by this overlay thread.
  let pixel = unsafe { windows::Win32::Graphics::Gdi::GetPixel(dc, x, y) };
  if pixel.0 == u32::MAX {
    tracing::warn!(toolbar, "Could not sample native overlay panel background");
  } else {
    tracing::info!(
      panel = if toolbar {
        "drawing toolbar"
      } else {
        "size indicator"
      },
      red = pixel.0 & 255,
      green = (pixel.0 >> 8) & 255,
      blue = (pixel.0 >> 16) & 255,
      "Native overlay background pixel"
    );
  }
  SAMPLED.with(|value| value.set(value.get() | bit));
}
