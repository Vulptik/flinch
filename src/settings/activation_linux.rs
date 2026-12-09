//! Bringing an open window forward. On Wayland a client may only raise its own window with an
//! XDG activation token the compositor issued for a user action, such as a click in the tray
//! menu; winit's `focus_window` does nothing there. X11 focuses the window directly.

use flinch_settings::slint::winit_030::winit;

/// Raises `window` with the token of the click that asked for it. Without one, X11 still focuses
/// it, and on Wayland its taskbar entry asks for attention instead.
pub(crate) fn raise(window: &flinch_settings::slint::Window, activation: Option<String>) {
  use flinch_settings::slint::winit_030::WinitWindowAccessor;
  use winit::platform::startup_notify::WindowExtStartupNotify;
  window.with_winit_window(|native| match activation {
    Some(token) => native.activate_with_token(winit::window::ActivationToken::from_raw(token)),
    None => {
      native.focus_window();
      if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        native.request_user_attention(Some(winit::window::UserAttentionType::Informational));
      }
    },
  });
}

/// The XDG activation token of the tray click being handled, read on the tray's own thread
/// before the request moves elsewhere. KDE sends the token just before the click, but it may
/// arrive slightly after it, so a missing one is asked for again for a few milliseconds.
pub(crate) fn tray_token() -> Option<String> {
  for attempt in 0..5 {
    if let Some(token) = ksni::current_xdg_activation_token() {
      return Some(token);
    }
    if attempt < 4 {
      std::thread::sleep(std::time::Duration::from_millis(1));
    }
  }
  None
}
