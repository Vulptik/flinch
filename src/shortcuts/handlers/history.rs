//! History shortcut handler
//!
//! ## Handler
//! - `register_history_shortcut` - Opens the History window, or brings it forward (default
//!   unassigned)

use std::sync::Mutex;
use std::time::Instant;

use crate::app::context::AppHandle;
use crate::app::hotkeys::{GlobalShortcutExt, Shortcut, ShortcutEvent};

use super::common::debounce_check;

pub(crate) fn register_history_shortcut(
  app: &AppHandle,
  shortcut_str: String,
) -> Result<(), String> {
  let shortcut: Shortcut = shortcut_str.parse().map_err(|error| {
    tracing::error!(
      operation = "register_history_shortcut",
      shortcut = %shortcut_str,
      %error,
      "Failed to parse History shortcut"
    );
    format!("Failed to parse History shortcut '{shortcut_str}': {error}")
  })?;
  let last_trigger: Mutex<Option<Instant>> = Mutex::new(None);
  let handler = move |app: &AppHandle, _shortcut: &Shortcut, _event: ShortcutEvent| {
    if !debounce_check(&last_trigger) || !may_open(app) {
      return;
    }
    if let Err(error) = crate::settings::recent_window::open(app, None) {
      tracing::error!(
        operation = "shortcut_handler",
        shortcut_type = "history",
        %error,
        "Cannot open History"
      );
    }
  };
  app
    .global_shortcut()
    .on_shortcut(shortcut, handler)
    .map_err(|error| {
      tracing::error!(
        operation = "register_history_shortcut",
        shortcut = %shortcut_str,
        %error,
        "Failed to register History shortcut"
      );
      format!("Failed to register History shortcut '{shortcut_str}': {error}")
    })?;
  tracing::info!(
    operation = "register_history_shortcut",
    shortcut = %shortcut_str,
    "Registered History shortcut"
  );
  Ok(())
}

/// Not while an area is being picked: the window would open behind the frozen screen.
fn may_open(app: &AppHandle) -> bool {
  let picking = app
    .try_state::<crate::state::OverlayActivityState>()
    .is_some_and(|state| state.is_any_active());
  if picking {
    tracing::debug!("History shortcut ignored while an overlay is open");
  }
  !picking
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn history_stays_closed_while_an_area_is_picked() {
    let app = AppHandle::isolated(crate::config::Config::default(), std::path::PathBuf::new());
    assert!(may_open(&app));
    let state = app
      .try_state::<crate::state::OverlayActivityState>()
      .unwrap();
    assert!(state.try_claim_screenshot());
    assert!(!may_open(&app));
    state.release_screenshot();
    assert!(may_open(&app));
  }
}
