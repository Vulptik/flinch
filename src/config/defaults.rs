// src/config/defaults.rs
// Default values for configuration fields

use super::{NotificationPosition, SaveLocationMode, ScreenshotFormat};
use crate::video::config::VideoQuality;

pub fn default_auto_start() -> bool {
  false
}

// Mac keyboards have no Print Screen key, and macOS keeps ⌘⇧3 to ⌘⇧6 for its
// own screenshots.
pub fn default_screenshot_area_shortcut() -> String {
  #[cfg(not(target_os = "macos"))]
  return "Ctrl+PrintScreen".to_string();
  #[cfg(target_os = "macos")]
  return "Shift+Command+2".to_string();
}

pub fn default_screenshot_fullscreen_shortcut() -> String {
  #[cfg(windows)]
  return "Shift+PrintScreen".to_string();
  // GNOME keeps Shift+Print for its own screenshot.
  #[cfg(not(any(windows, target_os = "macos")))]
  return "Ctrl+Shift+PrintScreen".to_string();
  #[cfg(target_os = "macos")]
  return "Shift+Command+1".to_string();
}

pub fn default_screenshot_active_window_shortcut() -> String {
  #[cfg(windows)]
  return "Alt+PrintScreen".to_string();
  // GNOME keeps Alt+Print for its own window screenshot.
  #[cfg(not(any(windows, target_os = "macos")))]
  return "Ctrl+Alt+PrintScreen".to_string();
  #[cfg(target_os = "macos")]
  return "Shift+Command+7".to_string();
}

/// Unassigned by default so an update never takes a key from another app.
pub fn default_screenshot_edit_shortcut() -> String {
  String::new()
}

pub fn default_selection_magnifier() -> bool {
  true
}

/// Unassigned by default so an update never takes a key from another app.
pub fn default_copy_text_shortcut() -> String {
  String::new()
}

/// Unassigned by default so an update never takes a key from another app.
pub fn default_color_picker_shortcut() -> String {
  String::new()
}

/// Unassigned by default so an update never takes a key from another app.
pub fn default_last_region_shortcut() -> String {
  String::new()
}

/// Unassigned by default so an update never takes a key from another app.
pub fn default_history_shortcut() -> String {
  String::new()
}

pub fn default_screenshot_format() -> ScreenshotFormat {
  ScreenshotFormat::Png
}

pub fn default_screenshot_quality() -> u8 {
  90
}

/// On by default: large PNGs, typically games and photos, become much smaller JPGs.
pub fn default_screenshot_large_png_as_jpg() -> bool {
  true
}

// Save location defaults
pub fn default_save_location_mode() -> SaveLocationMode {
  SaveLocationMode::SystemFolders
}

pub fn default_single_folder_subfolder_template() -> Option<String> {
  Some(crate::capture_subfolder::DEFAULT_TEMPLATE.to_string())
}

pub fn default_video_fps() -> u32 {
  30
}

pub fn default_video_quality() -> VideoQuality {
  VideoQuality::Medium
}

pub fn default_video_hardware_encoding() -> bool {
  true
}

pub fn default_record_area_shortcut() -> String {
  String::new()
}

pub fn default_record_fullscreen_shortcut() -> String {
  String::new()
}

pub fn default_record_active_window_shortcut() -> String {
  String::new()
}

pub fn default_record_audio() -> bool {
  false
}

pub fn default_show_cursor() -> bool {
  true
}

// Language default — reads OS locale and maps to a supported tag
pub fn default_language() -> String {
  let locale = sys_locale::get_locale().unwrap_or_default();
  let lang = locale.split(['-', '_']).next().unwrap_or("en");
  match lang {
    "fr" => "fr",
    "de" => "de",
    "es" => "es",
    "it" => "it",
    _ => "en",
  }
  .to_string()
}

/// Reads the language chosen in website setup (`HKCU\Software\FlinchInstaller`, `Language`).
/// Setup writes it only when the choice differs from the Windows display language, and its
/// uninstall removes it. A missing key or value, or any read failure, returns `None`; the
/// caller validates the value.
#[cfg(windows)]
pub fn installer_language() -> Option<String> {
  read_user_short_string(
    windows::core::w!("Software\\FlinchInstaller"),
    windows::core::w!("Language"),
  )
}

/// Linux has no website setup, so there is never a setup language choice.
#[cfg(not(windows))]
pub fn installer_language() -> Option<String> {
  None
}

/// Reads a short `REG_SZ` value under `HKEY_CURRENT_USER`. Values longer than the buffer are
/// treated as unreadable, since no supported language tag is that long.
#[cfg(windows)]
fn read_user_short_string(
  key: windows::core::PCWSTR,
  name: windows::core::PCWSTR,
) -> Option<String> {
  use windows::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
  };
  let mut data = [0u16; 16];
  let mut size = std::mem::size_of_val(&data) as u32;
  // SAFETY: callers pass NUL-terminated `w!` literals, and `size` is the byte capacity of the
  // initialized `data` buffer, which outlives the call.
  let status = unsafe {
    RegGetValueW(
      HKEY_CURRENT_USER,
      key,
      name,
      RRF_RT_REG_SZ,
      None,
      Some(data.as_mut_ptr().cast()),
      Some(&mut size),
    )
  };
  if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
    return None;
  }
  if status != ERROR_SUCCESS {
    tracing::debug!(
      operation = "load_config",
      field = "language",
      status = status.0,
      "Cannot read the setup language choice"
    );
    return None;
  }
  let units = (size as usize / 2).min(data.len());
  decode_reg_sz(&data[..units])
}

/// Decodes `REG_SZ` data, dropping only the trailing NUL terminators Windows adds. A NUL inside
/// the value or invalid UTF-16 makes the value unreadable rather than cutting it short.
#[cfg(windows)]
fn decode_reg_sz(data: &[u16]) -> Option<String> {
  let end = data
    .iter()
    .rposition(|unit| *unit != 0)
    .map_or(0, |last| last + 1);
  let value = &data[..end];
  if value.contains(&0) {
    tracing::debug!(
      operation = "load_config",
      field = "language",
      "Setup language choice contains an embedded NUL"
    );
    return None;
  }
  match String::from_utf16(value) {
    Ok(language) => Some(language),
    Err(error) => {
      tracing::debug!(
        operation = "load_config",
        field = "language",
        error = %error,
        "Setup language choice is not valid text"
      );
      None
    },
  }
}

// Notification overlay defaults
pub fn default_notifications_enabled() -> bool {
  true
}

pub fn default_notification_sound() -> bool {
  true
}

pub fn default_notification_position() -> NotificationPosition {
  NotificationPosition::BottomRight
}

pub fn default_notification_duration_ms() -> u64 {
  3000
}

// GIF recording defaults
pub fn default_gif_shortcut() -> String {
  String::new()
}

pub fn default_gif_fps() -> u32 {
  15
}

pub fn default_gif_max_duration() -> u32 {
  10
}

pub fn default_filename_template() -> Option<String> {
  Some(crate::filename::DEFAULT_TEMPLATE.to_string())
}

pub fn default_recording_visibility_warning_dismissed() -> bool {
  false
}

pub fn default_check_for_updates() -> bool {
  true
}

#[cfg(test)]
mod tests {
  use super::*;

  #[cfg(windows)]
  #[test]
  fn missing_registry_value_reads_as_none() {
    // Read-only lookups of a key no app creates; nothing is written.
    assert_eq!(
      read_user_short_string(
        windows::core::w!("Software\\FlinchInstallerTestMissing"),
        windows::core::w!("Language"),
      ),
      None
    );
  }

  #[cfg(windows)]
  #[test]
  fn reg_sz_drops_trailing_terminators_and_rejects_embedded_nul() {
    let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    assert_eq!(decode_reg_sz(&units("fr\0")), Some("fr".to_string()));
    assert_eq!(decode_reg_sz(&units("fr\0\0\0")), Some("fr".to_string()));
    assert_eq!(decode_reg_sz(&units("fr")), Some("fr".to_string()));
    assert_eq!(decode_reg_sz(&units("\0")), Some(String::new()));
    assert_eq!(decode_reg_sz(&[]), Some(String::new()));
    assert_eq!(decode_reg_sz(&units("en\0fr\0")), None);
    assert_eq!(decode_reg_sz(&units("\0fr\0")), None);
    assert_eq!(decode_reg_sz(&[0xD800, 0]), None, "unpaired surrogate");
  }

  #[test]
  fn test_default_auto_start() {
    assert!(!default_auto_start());
  }

  #[test]
  fn test_default_screenshot_format() {
    assert_eq!(default_screenshot_format(), ScreenshotFormat::Png);
  }

  #[test]
  fn test_default_screenshot_quality() {
    assert_eq!(default_screenshot_quality(), 90);
  }

  #[test]
  fn large_pngs_are_saved_as_jpg_by_default() {
    assert!(default_screenshot_large_png_as_jpg());
  }

  #[test]
  fn test_default_video_fps() {
    assert_eq!(default_video_fps(), 30);
  }

  #[test]
  fn test_default_video_quality() {
    assert_eq!(default_video_quality(), VideoQuality::Medium);
  }

  #[test]
  fn test_default_show_cursor() {
    assert!(default_show_cursor());
  }

  #[test]
  fn test_default_gif_fps() {
    assert_eq!(default_gif_fps(), 15);
  }

  #[test]
  fn test_default_gif_max_duration() {
    assert_eq!(default_gif_max_duration(), 10);
  }

  #[test]
  fn test_default_gif_shortcut() {
    assert_eq!(default_gif_shortcut(), "");
  }

  #[test]
  fn test_default_screenshot_shortcuts() {
    let shortcuts = [
      default_screenshot_area_shortcut(),
      default_screenshot_fullscreen_shortcut(),
      default_screenshot_active_window_shortcut(),
    ];
    #[cfg(windows)]
    assert_eq!(
      shortcuts,
      ["Ctrl+PrintScreen", "Shift+PrintScreen", "Alt+PrintScreen"]
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    assert_eq!(
      shortcuts,
      [
        "Ctrl+PrintScreen",
        "Ctrl+Shift+PrintScreen",
        "Ctrl+Alt+PrintScreen"
      ]
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
      shortcuts,
      ["Shift+Command+2", "Shift+Command+1", "Shift+Command+7"]
    );
    // Stored the way the shortcut recorder writes them.
    for shortcut in &shortcuts {
      assert_eq!(
        &crate::shortcuts::registry::canonicalize_shortcut(shortcut),
        shortcut
      );
    }
  }

  #[test]
  fn test_default_save_location_mode() {
    assert_eq!(
      default_save_location_mode(),
      SaveLocationMode::SystemFolders
    );
  }

  #[test]
  fn test_default_single_folder_subfolder_template() {
    assert_eq!(
      default_single_folder_subfolder_template(),
      Some(crate::capture_subfolder::DEFAULT_TEMPLATE.to_string())
    );
  }
}
