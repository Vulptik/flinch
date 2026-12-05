//! Rounded corners and shadow for the Settings and dialog windows on Wayland. They are drawn inside a
//! transparent margin, which only OpenGL can present: Slint's software fallback hands Wayland
//! opaque buffers, and the margin would show black. So before the first window, check that
//! OpenGL will give Slint a surface with alpha, and keep square corners when it won't.

use std::{ffi::c_void, ptr::NonNull, sync::OnceLock};

use glutin::{
  api::egl::display::Display,
  config::{ConfigTemplateBuilder, GlConfig},
  context::{ContextApi, ContextAttributesBuilder, Version},
  display::GlDisplay,
};
use raw_window_handle::{RawDisplayHandle, WaylandDisplayHandle};

/// The transparent margin around the panel, in logical pixels.
const INSET: f32 = 24.0;

/// The margin for every Settings and dialog window of this run: the check runs once.
pub(crate) fn inset() -> f32 {
  static VALUE: OnceLock<f32> = OnceLock::new();
  *VALUE.get_or_init(|| {
    // X11 may run without a compositor, so square corners there.
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
      return 0.0;
    }
    match translucent_opengl() {
      Ok(()) => INSET,
      Err(error) => {
        tracing::info!(%error, "Flinch windows keep square corners: no OpenGL surface with alpha");
        0.0
      },
    }
  })
}

/// Whether Slint's Skia renderer will draw with OpenGL into a surface with alpha, on a
/// connection of its own to the same compositor.
fn translucent_opengl() -> Result<(), String> {
  let connection =
    wayland_client::Connection::connect_to_env().map_err(|error| error.to_string())?;
  let pointer = NonNull::new(connection.backend().display_ptr().cast::<c_void>())
    .ok_or("Wayland connection has no display")?;
  let handle = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(pointer));
  // SAFETY: the handle is the live display of `connection`, which outlives the EGL display.
  let display = unsafe { Display::new(handle) }.map_err(|error| error.to_string())?;
  let result = check(&display);
  // SAFETY: this EGL display belongs to the check's own Wayland connection and nothing else
  // uses it; terminating it before the connection closes keeps EGL from caching it.
  unsafe { display.terminate() };
  result
}

/// The config and context Slint's OpenGL surface would get (`init_glutin` in Slint's Skia
/// renderer; follow it when Slint updates).
fn check(display: &Display) -> Result<(), String> {
  // SAFETY: the display is initialized and the template is Slint's default one.
  let configs = unsafe { display.find_configs(ConfigTemplateBuilder::new().build()) }
    .map_err(|error| error.to_string())?;
  let config = configs
    .reduce(|chosen, config| {
      let gains_alpha = config.supports_transparency().unwrap_or(false)
        && !chosen.supports_transparency().unwrap_or(false);
      if gains_alpha || config.num_samples() < chosen.num_samples() {
        config
      } else {
        chosen
      }
    })
    .ok_or("No OpenGL configuration")?;
  if !config.supports_transparency().unwrap_or(false) {
    return Err("OpenGL configuration has no alpha".into());
  }
  let gles = |major, minor| {
    ContextAttributesBuilder::new()
      .with_context_api(ContextApi::Gles(Some(Version { major, minor })))
      .build(None)
  };
  // SAFETY: the config comes from this display; the context is dropped right away.
  unsafe {
    display
      .create_context(&config, &gles(3, 0))
      .or_else(|_| display.create_context(&config, &gles(2, 0)))
      .or_else(|_| display.create_context(&config, &ContextAttributesBuilder::new().build(None)))
  }
  .map(drop)
  .map_err(|error| error.to_string())
}
