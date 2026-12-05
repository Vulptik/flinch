//! Linux window setup: the settings typography uses Inter, embedded at build time (see
//! `build.rs` and `ui/fonts/`), and motion follows the desktop's animation preference.

use crate::ui::{
  RecentCapturesWindow, SettingsWindow, TextPanelWindow, TrayChoiceWindow, TrayMenuWindow,
  TrayRecentWindow, Typography,
};
use slint::ComponentHandle;

/// Inter's variable font covers every weight and optical size the windows use.
const FAMILY: &str = "Inter";

pub fn configure_fonts(window: &SettingsWindow) -> Result<(), Box<dyn std::error::Error>> {
  window
    .global::<crate::ui::Interaction>()
    .set_motion_enabled(motion_enabled());
  set_families(&window.global::<Typography>());
  Ok(())
}

/// Slint globals are per window, so each window receives the families.
pub fn configure_text_panel(window: &TextPanelWindow) -> Result<(), Box<dyn std::error::Error>> {
  window
    .global::<crate::ui::Interaction>()
    .set_motion_enabled(motion_enabled());
  set_families(&window.global::<Typography>());
  Ok(())
}

pub fn configure_recent_captures(
  window: &RecentCapturesWindow,
) -> Result<(), Box<dyn std::error::Error>> {
  window
    .global::<crate::ui::Interaction>()
    .set_motion_enabled(motion_enabled());
  set_families(&window.global::<Typography>());
  Ok(())
}

/// Both tray menu windows use the settings typography; motion stays off in menus.
pub fn configure_tray_menu(
  menu: &TrayMenuWindow,
  recent: &TrayRecentWindow,
  choice: &TrayChoiceWindow,
) -> Result<(), Box<dyn std::error::Error>> {
  set_families(&menu.global::<Typography>());
  set_families(&recent.global::<Typography>());
  set_families(&choice.global::<Typography>());
  Ok(())
}

fn set_families(families: &Typography<'_>) {
  families.set_text_family(FAMILY.into());
  families.set_small_family(FAMILY.into());
  families.set_display_family(FAMILY.into());
}

/// GNOME's animation switch, which the app's own overlays follow too. Without an answer
/// transitions stay off, as on Windows.
pub fn motion_enabled() -> bool {
  let output = std::process::Command::new("gsettings")
    .args(["get", "org.gnome.desktop.interface", "enable-animations"])
    .stderr(std::process::Stdio::null())
    .output();
  match output {
    Ok(output) if output.status.success() => parse_enabled(&output.stdout),
    Ok(output) => {
      eprintln!(
        "Settings animation preference unavailable ({}); transitions disabled.",
        output.status
      );
      false
    },
    Err(error) => {
      eprintln!("Settings animation preference unavailable; transitions disabled: {error}");
      false
    },
  }
}

fn parse_enabled(stdout: &[u8]) -> bool {
  String::from_utf8_lossy(stdout).trim() == "true"
}

#[cfg(test)]
mod tests {
  #[test]
  fn only_an_explicit_true_enables_motion() {
    assert!(super::parse_enabled(b"true\n"));
    assert!(!super::parse_enabled(b"false\n"));
    assert!(!super::parse_enabled(b""));
    assert!(!super::parse_enabled(b"No such schema"));
  }
}
