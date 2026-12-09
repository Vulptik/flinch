//! Linux hotkey backends behind the shared hotkey registry.
//!
//! - X11 sessions grab keys through the `global-hotkey` crate, as on Windows.
//! - GNOME on Wayland lets no app grab keys, so each shortcut becomes one of GNOME's own custom
//!   keyboard shortcuts running `flinch --hotkey <id>`; that launch forwards the id to the running
//!   instance (`instance_linux.rs`) and exits. Flinch owns only the entries under its own path
//!   prefix and leaves every other custom shortcut as it is.
//! - Sway lets no app grab keys either, so each shortcut becomes a Sway key binding running the
//!   same command, added over Sway's IPC socket (`hotkeys_sway.rs`).
//! - Inside Flatpak, and on other Wayland desktops, shortcuts go through the GlobalShortcuts
//!   portal (`hotkeys_portal.rs`); a desktop without it says so.

use global_hotkey::GlobalHotKeyManager;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use std::process::Command;

#[path = "hotkeys_portal.rs"]
mod portal;
#[path = "hotkeys_sway.rs"]
mod sway;
pub use portal::{confirm, describe, release_keys, set_language, unconfirmed};

/// Set once the portal route is chosen; read from any thread.
static PORTAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether shortcuts go through the GlobalShortcuts portal, where every registration may ask the
/// user: temporary ones (such as Settings' PrintScreen guard while recording a key) are skipped.
pub fn uses_portal() -> bool {
  PORTAL.load(std::sync::atomic::Ordering::Acquire)
}

/// Clears the portal route once its manager is gone, so a later manager starts fresh.
pub(super) fn reset_portal() {
  PORTAL.store(false, std::sync::atomic::Ordering::Release);
}

const SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const LIST_KEY: &str = "custom-keybindings";
const ENTRY_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
const PATH_ROOT: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/";
/// Flinch's entries: `<PATH_ROOT>flinch-<id>/`.
const PATH_PREFIX: &str = "flinch-";
/// GNOME's own bindings, checked so a key GNOME already uses is reported instead of silently
/// never reaching Flinch.
const GNOME_BINDING_SCHEMAS: [&str; 5] = [
  "org.gnome.shell.keybindings",
  "org.gnome.desktop.wm.keybindings",
  "org.gnome.mutter.keybindings",
  "org.gnome.mutter.wayland.keybindings",
  "org.gnome.settings-daemon.plugins.media-keys",
];
/// The switch a GNOME or Sway shortcut launches Flinch with.
pub const HOTKEY_SWITCH: &str = "--hotkey";

pub enum Manager {
  X11(GlobalHotKeyManager),
  Gnome,
  Sway(sway::Bindings),
  Portal(portal::Shortcuts),
  Unsupported,
}

impl Manager {
  pub fn new() -> Result<Self, String> {
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let wayland = session == "wayland" || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !wayland {
      return GlobalHotKeyManager::new()
        .map(Self::X11)
        .map_err(|error| error.to_string());
    }
    // Every Wayland route below writes to the developer's own desktop (GNOME's settings, Sway's
    // bindings, a portal session that may show a dialog), so unit tests take none of them unless
    // asked to.
    #[cfg(test)]
    if std::env::var_os("FLINCH_TEST_REAL_HOTKEYS").is_none() {
      return Ok(Self::Unsupported);
    }
    // GNOME's custom shortcuts live outside the sandbox, so Flatpak always takes the portal.
    if !crate::app::desktop_entry::sandboxed()
      && is_gnome(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())
    {
      // Entries from an earlier run carry an old executable path, or ids no longer in use.
      if let Err(error) = remove_entries(|_| true) {
        tracing::warn!(%error, "Cannot clear earlier Flinch shortcuts from GNOME");
      }
      return Ok(Self::Gnome);
    }
    // Likewise Sway's bindings, which run a command outside the sandbox.
    if !crate::app::desktop_entry::sandboxed() && std::env::var_os("SWAYSOCK").is_some() {
      match sway::Bindings::start() {
        Ok(bindings) => return Ok(Self::Sway(bindings)),
        Err(error) => tracing::warn!(%error, "Cannot add shortcuts to Sway"),
      }
    }
    match portal::Shortcuts::start() {
      Ok(shortcuts) => {
        PORTAL.store(true, std::sync::atomic::Ordering::Release);
        Ok(Self::Portal(shortcuts))
      },
      Err(error) => {
        tracing::warn!(%error, "No global shortcuts on this desktop");
        Ok(Self::Unsupported)
      },
    }
  }

  pub fn register(&self, hotkey: HotKey) -> Result<(), String> {
    match self {
      Self::X11(manager) => manager.register(hotkey).map_err(|error| error.to_string()),
      Self::Gnome => register_gnome(hotkey),
      Self::Sway(bindings) => bindings.register(hotkey, &launch_command(hotkey.id())?),
      Self::Portal(shortcuts) => shortcuts.register(hotkey),
      Self::Unsupported => Err(
        "Global shortcuts need GNOME, Sway, X11 or the GlobalShortcuts portal, which this desktop lacks"
          .into(),
      ),
    }
  }

  pub fn unregister(&self, hotkey: HotKey) -> Result<(), String> {
    match self {
      Self::X11(manager) => manager
        .unregister(hotkey)
        .map_err(|error| error.to_string()),
      Self::Gnome => {
        let path = entry_path(hotkey.id());
        remove_entries(|candidate| candidate == path)
      },
      Self::Sway(bindings) => bindings.unregister(hotkey),
      Self::Portal(shortcuts) => shortcuts.unregister(hotkey),
      Self::Unsupported => Ok(()),
    }
  }
}

fn is_gnome(desktop: &str) -> bool {
  desktop
    .split(':')
    .any(|part| part.eq_ignore_ascii_case("GNOME"))
}

fn entry_path(id: u32) -> String {
  format!("{PATH_ROOT}{PATH_PREFIX}{id}/")
}

/// The shell command a desktop shortcut runs to fire hotkey `id` in the running Flinch.
fn launch_command(id: u32) -> Result<String, String> {
  let executable = std::env::current_exe()
    .map_err(|error| format!("Cannot find the Flinch executable: {error}"))?;
  Ok(format!(
    "{} {HOTKEY_SWITCH} {id}",
    quote(&executable.to_string_lossy())
  ))
}

fn register_gnome(hotkey: HotKey) -> Result<(), String> {
  let accelerator = accelerator(&hotkey)?;
  let wanted = parse_accelerator(&accelerator)?;
  let path = entry_path(hotkey.id());
  if let Some(owner) = gnome_owner(&wanted, &path)? {
    return Err(format!("{accelerator} is already used by GNOME ({owner})"));
  }
  let command = launch_command(hotkey.id())?;
  let entry = format!("{ENTRY_SCHEMA}:{path}");
  gsettings(&["set", &entry, "name", &variant_string("Flinch")])?;
  gsettings(&["set", &entry, "command", &variant_string(&command)])?;
  gsettings(&["set", &entry, "binding", &variant_string(&accelerator)])?;
  let mut paths = custom_paths()?;
  if !paths.contains(&path) {
    paths.push(path);
    set_custom_paths(&paths)?;
  }
  Ok(())
}

/// Removes Flinch's own entries that `matches` selects, and their settings.
fn remove_entries(matches: impl Fn(&str) -> bool) -> Result<(), String> {
  let paths = custom_paths()?;
  let (ours, kept): (Vec<String>, Vec<String>) = paths.into_iter().partition(|path| {
    path
      .strip_prefix(PATH_ROOT)
      .is_some_and(|rest| rest.starts_with(PATH_PREFIX))
      && matches(path)
  });
  if ours.is_empty() {
    return Ok(());
  }
  set_custom_paths(&kept)?;
  for path in ours {
    gsettings(&["reset-recursively", &format!("{ENTRY_SCHEMA}:{path}")])?;
  }
  Ok(())
}

fn custom_paths() -> Result<Vec<String>, String> {
  Ok(quoted_strings(&gsettings(&["get", SCHEMA, LIST_KEY])?))
}

fn set_custom_paths(paths: &[String]) -> Result<(), String> {
  let list = paths
    .iter()
    .map(|path| variant_string(path))
    .collect::<Vec<_>>()
    .join(", ");
  gsettings(&["set", SCHEMA, LIST_KEY, &format!("[{list}]")]).map(|_| ())
}

/// The GNOME binding or other custom shortcut already using `wanted`, if any; `own` is skipped.
fn gnome_owner(wanted: &Accelerator, own: &str) -> Result<Option<String>, String> {
  for schema in GNOME_BINDING_SCHEMAS {
    let listing = match gsettings(&["list-recursively", schema]) {
      Ok(listing) => listing,
      // A schema missing from this GNOME version has nothing to collide with.
      Err(_) => continue,
    };
    for line in listing.lines() {
      let mut parts = line.splitn(3, ' ');
      let (Some(_), Some(key), Some(value)) = (parts.next(), parts.next(), parts.next()) else {
        continue;
      };
      if quoted_strings(value)
        .iter()
        .filter_map(|binding| parse_accelerator(binding).ok())
        .any(|binding| binding == *wanted)
      {
        return Ok(Some(key.to_owned()));
      }
    }
  }
  for path in custom_paths()? {
    if path == own {
      continue;
    }
    let entry = format!("{ENTRY_SCHEMA}:{path}");
    let binding = gsettings(&["get", &entry, "binding"])?;
    if quoted_strings(&binding)
      .iter()
      .filter_map(|binding| parse_accelerator(binding).ok())
      .any(|binding| binding == *wanted)
    {
      let name = quoted_strings(&gsettings(&["get", &entry, "name"])?)
        .into_iter()
        .next()
        .unwrap_or_default();
      return Ok(Some(format!("custom shortcut \"{name}\"")));
    }
  }
  Ok(None)
}

fn gsettings(args: &[&str]) -> Result<String, String> {
  let output = Command::new("gsettings")
    .args(args)
    .output()
    .map_err(|error| format!("Cannot run gsettings: {error}"))?;
  if !output.status.success() {
    return Err(format!(
      "gsettings {} failed: {}",
      args.first().copied().unwrap_or_default(),
      String::from_utf8_lossy(&output.stderr).trim()
    ));
  }
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A GVariant string literal.
fn variant_string(value: &str) -> String {
  format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The single-quoted strings in a printed GVariant value, unescaped.
fn quoted_strings(value: &str) -> Vec<String> {
  let mut strings = Vec::new();
  let mut chars = value.chars();
  while let Some(c) = chars.next() {
    if c != '\'' && c != '"' {
      continue;
    }
    let quote = c;
    let mut text = String::new();
    while let Some(c) = chars.next() {
      match c {
        '\\' => {
          if let Some(escaped) = chars.next() {
            text.push(escaped);
          }
        },
        c if c == quote => break,
        c => text.push(c),
      }
    }
    strings.push(text);
  }
  strings
}

/// A command argument quoted for GNOME and Sway, which run shortcut commands through a shell.
fn quote(argument: &str) -> String {
  format!("'{}'", argument.replace('\'', "'\\''"))
}

#[derive(Debug, PartialEq, Eq)]
struct Accelerator {
  control: bool,
  shift: bool,
  alt: bool,
  super_key: bool,
  key: String,
}

/// GNOME's accelerator for a Flinch shortcut, e.g. `<Control>Print`.
fn accelerator(hotkey: &HotKey) -> Result<String, String> {
  let key =
    key_name(hotkey.key).ok_or_else(|| format!("{:?} has no GNOME key name", hotkey.key))?;
  let mut text = String::new();
  if hotkey.mods.contains(Modifiers::CONTROL) {
    text.push_str("<Control>");
  }
  if hotkey.mods.contains(Modifiers::SHIFT) {
    text.push_str("<Shift>");
  }
  if hotkey.mods.contains(Modifiers::ALT) {
    text.push_str("<Alt>");
  }
  // `HotKey::new` folds the legacy Super flag into Meta.
  if hotkey.mods.contains(Modifiers::META) {
    text.push_str("<Super>");
  }
  text.push_str(&key);
  Ok(text)
}

/// Reads a GNOME accelerator into comparable parts; `<Primary>` and `<Ctrl>` are Control.
fn parse_accelerator(text: &str) -> Result<Accelerator, String> {
  let mut accelerator = Accelerator {
    control: false,
    shift: false,
    alt: false,
    super_key: false,
    key: String::new(),
  };
  let mut rest = text.trim();
  while let Some(stripped) = rest.strip_prefix('<') {
    let (modifier, after) = stripped
      .split_once('>')
      .ok_or_else(|| format!("Unclosed modifier in {text}"))?;
    match modifier.to_ascii_lowercase().as_str() {
      "control" | "ctrl" | "primary" => accelerator.control = true,
      "shift" => accelerator.shift = true,
      "alt" | "mod1" => accelerator.alt = true,
      "super" | "meta" | "mod4" => accelerator.super_key = true,
      other => return Err(format!("Unknown modifier {other} in {text}")),
    }
    rest = after;
  }
  if rest.is_empty() {
    return Err(format!("No key in {text}"));
  }
  accelerator.key = rest.to_ascii_lowercase();
  Ok(accelerator)
}

fn key_name(code: Code) -> Option<String> {
  let name = match code {
    Code::PrintScreen => "Print",
    Code::Space => "space",
    Code::Enter => "Return",
    Code::Escape => "Escape",
    Code::Tab => "Tab",
    Code::Backspace => "BackSpace",
    Code::Delete => "Delete",
    Code::Insert => "Insert",
    Code::Home => "Home",
    Code::End => "End",
    Code::PageUp => "Page_Up",
    Code::PageDown => "Page_Down",
    Code::ArrowUp => "Up",
    Code::ArrowDown => "Down",
    Code::ArrowLeft => "Left",
    Code::ArrowRight => "Right",
    Code::Minus => "minus",
    Code::Equal => "equal",
    Code::BracketLeft => "bracketleft",
    Code::BracketRight => "bracketright",
    Code::Backslash => "backslash",
    Code::Semicolon => "semicolon",
    Code::Quote => "apostrophe",
    Code::Comma => "comma",
    Code::Period => "period",
    Code::Slash => "slash",
    Code::Backquote => "grave",
    Code::Pause => "Pause",
    Code::ScrollLock => "Scroll_Lock",
    Code::NumpadAdd => "KP_Add",
    Code::NumpadSubtract => "KP_Subtract",
    Code::NumpadMultiply => "KP_Multiply",
    Code::NumpadDivide => "KP_Divide",
    Code::NumpadDecimal => "KP_Decimal",
    Code::NumpadEnter => "KP_Enter",
    other => {
      let debug = format!("{other:?}");
      if let Some(letter) = debug.strip_prefix("Key") {
        return (letter.len() == 1).then(|| letter.to_ascii_lowercase());
      }
      if let Some(digit) = debug.strip_prefix("Digit") {
        return (digit.len() == 1).then(|| digit.to_owned());
      }
      if let Some(digit) = debug.strip_prefix("Numpad") {
        return (digit.len() == 1 && digit.chars().all(|c| c.is_ascii_digit()))
          .then(|| format!("KP_{digit}"));
      }
      if let Some(number) = debug.strip_prefix('F')
        && number.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))
      {
        return Some(debug);
      }
      return None;
    },
  };
  Some(name.to_owned())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn hotkey(text: &str) -> HotKey {
    text.parse().expect("valid shortcut")
  }

  #[test]
  fn flinch_shortcuts_become_gnome_accelerators() {
    assert_eq!(
      accelerator(&hotkey("Ctrl+PrintScreen")).as_deref(),
      Ok("<Control>Print")
    );
    assert_eq!(
      accelerator(&hotkey("Ctrl+Shift+Alt+S")).as_deref(),
      Ok("<Control><Shift><Alt>s")
    );
    assert_eq!(accelerator(&hotkey("Super+F9")).as_deref(), Ok("<Super>F9"));
    assert_eq!(accelerator(&hotkey("Alt+5")).as_deref(), Ok("<Alt>5"));
    assert_eq!(
      accelerator(&hotkey("Shift+PageDown")).as_deref(),
      Ok("<Shift>Page_Down")
    );
  }

  #[test]
  fn gnome_accelerators_compare_regardless_of_spelling_and_order() {
    let flinch = parse_accelerator("<Control>Print").expect("parse");
    assert_eq!(parse_accelerator("<Primary>print"), Ok(flinch));
    assert_eq!(
      parse_accelerator("<Shift><Ctrl>s"),
      parse_accelerator("<Control><Shift>S")
    );
    assert_ne!(
      parse_accelerator("Print").expect("parse"),
      parse_accelerator("<Control>Print").expect("parse")
    );
    assert!(parse_accelerator("<Control>").is_err());
    assert!(parse_accelerator("<Hyper>x").is_err());
  }

  #[test]
  fn printed_gvariant_values_unquote() {
    assert_eq!(
      quoted_strings("['/a/flinch-1/', '/b/']"),
      vec!["/a/flinch-1/".to_owned(), "/b/".to_owned()]
    );
    assert_eq!(quoted_strings("'it\\'s'"), vec!["it's".to_owned()]);
    assert_eq!(quoted_strings("@as []"), Vec::<String>::new());
    assert_eq!(variant_string("it's"), "'it\\'s'");
    assert_eq!(quote("/opt/my app/flinch"), "'/opt/my app/flinch'");
    assert_eq!(quote("it's"), "'it'\\''s'");
  }

  #[test]
  fn only_gnome_sessions_take_the_gnome_route() {
    assert!(is_gnome("ubuntu:GNOME"));
    assert!(is_gnome("GNOME"));
    assert!(!is_gnome("KDE"));
    assert!(!is_gnome(""));
  }
}
