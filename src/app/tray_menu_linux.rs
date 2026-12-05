//! The tray menu on Linux. Flinch's own Slint menu is built on Win32 windows; on Linux the
//! desktop shell draws the tray's menu from the native menu (StatusNotifierItem over D-Bus), so
//! the native menu is always the one in use and the Slint menu hooks have nothing to do.

use flinch_settings::slint::winit_030::winit::window::WindowAttributes;

use super::context::AppHandle;

/// No window needs the menu's taskbar or activation attributes.
pub(crate) fn window_attributes(attributes: WindowAttributes) -> WindowAttributes {
  attributes
}

/// Called once the tray exists, on its owner thread: the native menu is attached right away, and
/// later tray updates rebuild it.
pub(crate) fn schedule_prewarm(app: &AppHandle) {
  super::tray::use_native_menu(app, false);
}

/// Never reached: right-click opens the shell's menu, since the native menu is always in use.
pub(crate) fn request_open(_app: &AppHandle, _x: i32, _y: i32) {}

pub(crate) fn uses_native_menu() -> bool {
  true
}

pub(crate) fn refresh() {}

pub(crate) fn focus_changed() {}

pub(crate) fn shutdown() {}
