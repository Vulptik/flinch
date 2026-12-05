//! Shortcuts on Sway, which lets no app grab keys: each shortcut becomes a Sway key binding,
//! added at runtime over Sway's IPC socket, running `flinch --hotkey <id>`; that launch forwards
//! the id to the running instance. A key Sway's own config already binds is reported instead of
//! taken over, and a config reload, which drops runtime bindings, gets them added again.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use global_hotkey::hotkey::{HotKey, Modifiers};

use super::{Accelerator, key_name};

const MAGIC: &[u8; 6] = b"i3-ipc";
const HEADER: usize = 14;
const RUN_COMMAND: u32 = 0;
const SUBSCRIBE: u32 = 2;
const GET_VERSION: u32 = 7;
const GET_CONFIG: u32 = 9;
/// Events carry the high bit in their type.
const EVENT: u32 = 1 << 31;
/// Larger replies are refused rather than read.
const MAX_REPLY: usize = 16 * 1024 * 1024;
/// How long a request waits for Sway.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// `include` files nested deeper than this are skipped.
const MAX_INCLUDE_DEPTH: usize = 8;

/// Flinch's bindings by hotkey id: Sway's key combination and the command it runs.
type ById = BTreeMap<u32, (String, String)>;
type Bound = Arc<Mutex<ById>>;

pub struct Bindings {
  bound: Bound,
}

impl Bindings {
  /// Connects to the running Sway and follows its config reloads.
  pub fn start() -> Result<Self, String> {
    let socket = socket()?;
    request(&mut connect(&socket)?, GET_VERSION, "")?;
    let bound = Bound::default();
    let watched = bound.clone();
    std::thread::Builder::new()
      .name("sway reloads".into())
      .spawn(move || {
        if let Err(error) = follow_reloads(&socket, &watched) {
          tracing::warn!(%error, "Flinch shortcuts no longer follow Sway config reloads");
        }
      })
      .map_err(|error| format!("Cannot follow Sway config reloads: {error}"))?;
    Ok(Self { bound })
  }

  /// Binds `hotkey` in Sway to `command`, unless Sway's config already binds its keys.
  pub fn register(&self, hotkey: HotKey, command: &str) -> Result<(), String> {
    let keys = sway_keys(&hotkey)?;
    bind(&keys, command)?;
    lock(&self.bound)?.insert(hotkey.id(), (keys, command.to_owned()));
    Ok(())
  }

  pub fn unregister(&self, hotkey: HotKey) -> Result<(), String> {
    let Some((keys, _)) = lock(&self.bound)?.remove(&hotkey.id()) else {
      return Ok(());
    };
    run(&format!("unbindsym {keys}"))
  }
}

fn lock(bound: &Bound) -> Result<MutexGuard<'_, ById>, String> {
  bound
    .lock()
    .map_err(|error| format!("Sway bindings unavailable: {error}"))
}

fn bind(keys: &str, command: &str) -> Result<(), String> {
  let wanted = parse_keys(keys).ok_or_else(|| format!("Unreadable Sway keys {keys}"))?;
  if let Some(owner) = config_owner(&wanted)? {
    return Err(format!("{keys} is already used by Sway ({owner})"));
  }
  // Flinch's own earlier binding (one left by a crash) is replaced without Sway's warning bar.
  run(&bind_command(keys, command)?)
}

/// Sway strips one level of quotes from a command's words and unescapes nothing, so the shell
/// command goes in double quotes whole, and one holding a double quote cannot be passed.
fn bind_command(keys: &str, command: &str) -> Result<String, String> {
  if command.contains('"') {
    return Err(format!(
      "Sway cannot run {command}: it holds a double quote"
    ));
  }
  Ok(format!("bindsym --no-warn {keys} exec \"{command}\""))
}

/// Adds the bindings again after each config reload, which drops runtime bindings.
fn follow_reloads(socket: &Path, bound: &Bound) -> Result<(), String> {
  let mut stream = connect(socket)?;
  stream
    .set_read_timeout(None)
    .map_err(|error| format!("Cannot wait for Sway events: {error}"))?;
  request(&mut stream, SUBSCRIBE, r#"["workspace"]"#)?;
  loop {
    let (kind, payload) = read_message(&mut stream)?;
    if kind & EVENT == 0 {
      continue;
    }
    let event: serde_json::Value =
      serde_json::from_str(&payload).map_err(|error| format!("Unreadable Sway event: {error}"))?;
    if event.get("change").and_then(serde_json::Value::as_str) != Some("reload") {
      continue;
    }
    let bindings: Vec<(String, String)> = lock(bound)?.values().cloned().collect();
    for (keys, command) in bindings {
      if let Err(error) = bind(&keys, &command) {
        tracing::warn!(%error, keys, "Cannot add a Flinch shortcut again after a Sway reload");
      }
    }
  }
}

fn socket() -> Result<PathBuf, String> {
  std::env::var_os("SWAYSOCK")
    .filter(|path| !path.is_empty())
    .map(PathBuf::from)
    .ok_or_else(|| "Not a Sway session".to_owned())
}

fn connect(socket: &Path) -> Result<UnixStream, String> {
  let stream =
    UnixStream::connect(socket).map_err(|error| format!("Cannot reach Sway: {error}"))?;
  stream
    .set_read_timeout(Some(REPLY_TIMEOUT))
    .map_err(|error| format!("Cannot reach Sway: {error}"))?;
  Ok(stream)
}

/// Sends one message and returns the reply's payload, skipping events that arrive first.
fn request(stream: &mut UnixStream, kind: u32, payload: &str) -> Result<String, String> {
  let length = u32::try_from(payload.len()).map_err(|_| "Sway request too large".to_owned())?;
  let mut message = Vec::with_capacity(HEADER + payload.len());
  message.extend_from_slice(MAGIC);
  message.extend_from_slice(&length.to_ne_bytes());
  message.extend_from_slice(&kind.to_ne_bytes());
  message.extend_from_slice(payload.as_bytes());
  stream
    .write_all(&message)
    .map_err(|error| format!("Cannot write to Sway: {error}"))?;
  loop {
    let (reply, body) = read_message(stream)?;
    if reply == kind {
      return Ok(body);
    }
  }
}

fn read_message(stream: &mut UnixStream) -> Result<(u32, String), String> {
  let mut header = [0u8; HEADER];
  stream
    .read_exact(&mut header)
    .map_err(|error| format!("Cannot read from Sway: {error}"))?;
  if &header[..6] != MAGIC {
    return Err("Sway sent an unknown message".into());
  }
  let field = |range: std::ops::Range<usize>| -> Result<u32, String> {
    let bytes: [u8; 4] = header[range]
      .try_into()
      .map_err(|_| "Short Sway header".to_owned())?;
    Ok(u32::from_ne_bytes(bytes))
  };
  let length = field(6..10)? as usize;
  let kind = field(10..14)?;
  if length > MAX_REPLY {
    return Err("Sway sent too large a message".into());
  }
  let mut body = vec![0u8; length];
  stream
    .read_exact(&mut body)
    .map_err(|error| format!("Cannot read from Sway: {error}"))?;
  Ok((kind, String::from_utf8_lossy(&body).into_owned()))
}

/// Runs a Sway command, failing if Sway refused it.
fn run(command: &str) -> Result<(), String> {
  let reply = request(&mut connect(&socket()?)?, RUN_COMMAND, command)?;
  let results: Vec<serde_json::Value> =
    serde_json::from_str(&reply).map_err(|error| format!("Unreadable Sway reply: {error}"))?;
  for result in results {
    if result.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
      let error = result
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("no reason given");
      return Err(format!("Sway refused \"{command}\": {error}"));
    }
  }
  Ok(())
}

/// Sway's key combination for a Flinch shortcut, e.g. `Ctrl+Alt+r`.
fn sway_keys(hotkey: &HotKey) -> Result<String, String> {
  let key = key_name(hotkey.key).ok_or_else(|| format!("{:?} has no Sway key name", hotkey.key))?;
  let mut parts = Vec::new();
  for (modifier, name) in [
    (Modifiers::CONTROL, "Ctrl"),
    (Modifiers::SHIFT, "Shift"),
    (Modifiers::ALT, "Alt"),
    // `HotKey::new` folds the legacy Super flag into Meta.
    (Modifiers::META, "Mod4"),
  ] {
    if hotkey.mods.contains(modifier) {
      parts.push(name);
    }
  }
  parts.push(&key);
  Ok(parts.join("+"))
}

/// Reads a Sway key combination into comparable parts; `None` for modifiers Flinch never uses.
fn parse_keys(text: &str) -> Option<Accelerator> {
  let mut parts: Vec<&str> = text.split('+').collect();
  let key = parts.pop().filter(|key| !key.is_empty())?;
  let mut keys = Accelerator {
    control: false,
    shift: false,
    alt: false,
    super_key: false,
    key: key.to_ascii_lowercase(),
  };
  for modifier in parts {
    match modifier.to_ascii_lowercase().as_str() {
      "ctrl" | "control" => keys.control = true,
      "shift" => keys.shift = true,
      "alt" | "mod1" => keys.alt = true,
      "mod4" | "super" | "logo" => keys.super_key = true,
      _ => return None,
    }
  }
  Some(keys)
}

/// The command Sway's config binds to `wanted` in its default mode, if any.
fn config_owner(wanted: &Accelerator) -> Result<Option<String>, String> {
  let reply = request(&mut connect(&socket()?)?, GET_CONFIG, "")?;
  let reply: serde_json::Value =
    serde_json::from_str(&reply).map_err(|error| format!("Unreadable Sway config: {error}"))?;
  let text = reply
    .get("config")
    .and_then(serde_json::Value::as_str)
    .ok_or_else(|| "Sway sent no config".to_owned())?;
  let mut config = Config::default();
  config.read(text, main_config_dir().as_deref(), 0);
  Ok(
    config
      .bindings
      .into_iter()
      .find(|(keys, _)| keys == wanted)
      .map(|(_, command)| command),
  )
}

/// Where Sway looks for its config, so relative `include` paths resolve as Sway resolves them.
fn main_config_dir() -> Option<PathBuf> {
  let config = dirs::config_dir();
  let home = dirs::home_dir();
  [
    config.as_ref().map(|dir| dir.join("sway/config")),
    home.as_ref().map(|dir| dir.join(".sway/config")),
    config.as_ref().map(|dir| dir.join("i3/config")),
    home.as_ref().map(|dir| dir.join(".i3/config")),
    Some(PathBuf::from("/etc/sway/config")),
    Some(PathBuf::from("/etc/i3/config")),
  ]
  .into_iter()
  .flatten()
  .find(|path| path.is_file())
  .and_then(|path| path.parent().map(Path::to_path_buf))
}

/// The default mode's key bindings, read from a config and the files it includes.
#[derive(Default)]
struct Config {
  /// `set` variables, applied to the lines after them.
  variables: Vec<(String, String)>,
  bindings: Vec<(Accelerator, String)>,
}

impl Config {
  fn read(&mut self, text: &str, dir: Option<&Path>, depth: usize) {
    // Lines inside other blocks (`mode`, `bar`, `input`...) bind nothing in the default mode.
    let mut skipped_blocks = 0usize;
    let mut binding_block = false;
    for line in text.lines() {
      let line = line.trim();
      if line.is_empty() || line.starts_with('#') {
        continue;
      }
      if binding_block {
        if line.starts_with('}') {
          binding_block = false;
        } else {
          let line = self.substitute(line);
          self.add_binding(&line);
        }
        continue;
      }
      if skipped_blocks > 0 {
        if line.starts_with('}') {
          skipped_blocks -= 1;
        } else if line.ends_with('{') {
          skipped_blocks += 1;
        }
        continue;
      }
      let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
      let rest = rest.trim();
      match word {
        "set" => {
          let (name, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
          let value = self.substitute(value.trim());
          self.variables.retain(|(known, _)| known != name);
          self.variables.push((name.to_owned(), value));
          // Longest first, so `$mod` never replaces the start of `$modifier`.
          self
            .variables
            .sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
        },
        "bindsym" => {
          let rest = self.substitute(rest);
          if rest.ends_with('{') {
            binding_block = true;
          } else {
            self.add_binding(&rest);
          }
        },
        "include" if depth < MAX_INCLUDE_DEPTH => {
          for path in include_paths(&self.substitute(rest), dir) {
            if let Ok(text) = std::fs::read_to_string(&path) {
              self.read(&text, path.parent(), depth + 1);
            }
          }
        },
        _ if line.ends_with('{') => skipped_blocks = 1,
        _ => {},
      }
    }
  }

  /// `[--flags] keys command`.
  fn add_binding(&mut self, binding: &str) {
    let mut words = binding
      .split_whitespace()
      .skip_while(|word| word.starts_with("--"));
    let Some(keys) = words.next().and_then(parse_keys) else {
      return;
    };
    let command = words.collect::<Vec<_>>().join(" ");
    self.bindings.push((keys, command));
  }

  fn substitute(&self, text: &str) -> String {
    let mut text = text.to_owned();
    for (name, value) in &self.variables {
      text = text.replace(name.as_str(), value);
    }
    text
  }
}

/// The files an `include` names: `~` and environment variables expanded, relative to `dir`, and
/// a wildcard in the file name matched against that folder, in name order.
fn include_paths(pattern: &str, dir: Option<&Path>) -> Vec<PathBuf> {
  let expanded = expand_environment(pattern.trim().trim_matches('"'));
  let path = match expanded.strip_prefix("~/") {
    Some(rest) => match dirs::home_dir() {
      Some(home) => home.join(rest),
      None => return Vec::new(),
    },
    None => PathBuf::from(&expanded),
  };
  let path = match dir {
    Some(dir) if path.is_relative() => dir.join(path),
    _ => path,
  };
  let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
    return Vec::new();
  };
  if !name.contains(['*', '?']) {
    return vec![path];
  }
  let Some(folder) = path.parent() else {
    return Vec::new();
  };
  let Ok(entries) = std::fs::read_dir(folder) else {
    return Vec::new();
  };
  let mut paths: Vec<PathBuf> = entries
    .flatten()
    .filter(|entry| {
      entry
        .file_name()
        .to_str()
        .is_some_and(|candidate| wildcard_matches(name, candidate))
    })
    .map(|entry| entry.path())
    .collect();
  paths.sort();
  paths
}

/// `$NAME` and `${NAME}` from the environment; unknown names expand to nothing, as in a shell.
fn expand_environment(text: &str) -> String {
  let mut expanded = String::new();
  let mut chars = text.chars().peekable();
  while let Some(c) = chars.next() {
    if c != '$' {
      expanded.push(c);
      continue;
    }
    let braced = chars.next_if_eq(&'{').is_some();
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
      name.push(c);
    }
    if braced {
      chars.next_if_eq(&'}');
    }
    if name.is_empty() {
      expanded.push('$');
    } else {
      expanded.push_str(&std::env::var(&name).unwrap_or_default());
    }
  }
  expanded
}

/// Shell-style `*` and `?` matching over a whole name.
fn wildcard_matches(pattern: &str, name: &str) -> bool {
  let pattern: Vec<char> = pattern.chars().collect();
  let name: Vec<char> = name.chars().collect();
  let (mut p, mut n) = (0, 0);
  let mut star: Option<(usize, usize)> = None;
  while n < name.len() {
    match pattern.get(p) {
      Some('*') => {
        star = Some((p, n));
        p += 1;
      },
      Some(c) if *c == '?' || *c == name[n] => {
        p += 1;
        n += 1;
      },
      _ => match star {
        Some((star_p, star_n)) => {
          p = star_p + 1;
          n = star_n + 1;
          star = Some((star_p, star_n + 1));
        },
        None => return false,
      },
    }
  }
  pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
  use super::*;

  fn hotkey(text: &str) -> HotKey {
    text.parse().expect("valid shortcut")
  }

  fn keys(text: &str) -> Accelerator {
    parse_keys(text).expect("readable keys")
  }

  #[test]
  fn flinch_shortcuts_become_sway_keys() {
    assert_eq!(
      sway_keys(&hotkey("Ctrl+Alt+R")).as_deref(),
      Ok("Ctrl+Alt+r")
    );
    assert_eq!(
      sway_keys(&hotkey("Ctrl+Shift+Alt+S")).as_deref(),
      Ok("Ctrl+Shift+Alt+s")
    );
    assert_eq!(sway_keys(&hotkey("Super+F9")).as_deref(), Ok("Mod4+F9"));
    assert_eq!(
      sway_keys(&hotkey("Shift+PrintScreen")).as_deref(),
      Ok("Shift+Print")
    );
    assert_eq!(
      sway_keys(&hotkey("Alt+Shift+ArrowUp")).as_deref(),
      Ok("Shift+Alt+Up")
    );
  }

  #[test]
  fn the_command_reaches_the_shell_with_its_quotes() {
    let command = format!(
      "{} --hotkey 7",
      super::super::quote("/opt/it's mine/flinch")
    );
    assert_eq!(
      bind_command("Ctrl+Alt+r", &command).as_deref(),
      Ok("bindsym --no-warn Ctrl+Alt+r exec \"'/opt/it'\\''s mine/flinch' --hotkey 7\"")
    );
    assert!(bind_command("Ctrl+Alt+r", "'/opt/\"x\"/flinch' --hotkey 7").is_err());
  }

  #[test]
  fn sway_keys_compare_regardless_of_spelling_and_order() {
    assert_eq!(keys("Shift+Ctrl+R"), keys("Control+shift+r"));
    assert_eq!(keys("Mod1+Print"), keys("Alt+print"));
    assert_eq!(keys("Logo+x"), keys("Mod4+x"));
    assert_ne!(keys("Print"), keys("Ctrl+Print"));
    assert!(parse_keys("Mod5+x").is_none());
    assert!(parse_keys("Ctrl+").is_none());
  }

  #[test]
  fn the_default_mode_s_bindings_are_read_with_their_variables() {
    let mut config = Config::default();
    config.read(
      "# comment\n\
       set $mod Mod4\n\
       set $modifier Ctrl\n\
       set $shot grim -g\n\
       bindsym $mod+Shift+e exec swaynag\n\
       bindsym --release --to-code Print exec $shot\n\
       bindsym $modifier+Alt+r exec recorder\n\
       mode \"resize\" {\n\
         bindsym Ctrl+Alt+j resize grow\n\
       }\n\
       bar {\n\
         colors {\n\
           background #000000\n\
         }\n\
         bindsym Ctrl+Alt+k nothing\n\
       }\n\
       bindsym {\n\
         $mod+1 workspace 1\n\
         Ctrl+Alt+Up focus up\n\
       }\n",
      None,
      0,
    );
    let bound = |text: &str| {
      config
        .bindings
        .iter()
        .find(|(keys, _)| *keys == self::keys(text))
        .map(|(_, command)| command.clone())
    };
    assert_eq!(bound("Mod4+Shift+e").as_deref(), Some("exec swaynag"));
    assert_eq!(bound("Print").as_deref(), Some("exec grim -g"));
    assert_eq!(bound("Ctrl+Alt+r").as_deref(), Some("exec recorder"));
    assert_eq!(bound("Mod4+1").as_deref(), Some("workspace 1"));
    assert_eq!(bound("Ctrl+Alt+Up").as_deref(), Some("focus up"));
    assert_eq!(bound("Ctrl+Alt+j"), None, "another mode's binding");
    assert_eq!(bound("Ctrl+Alt+k"), None, "inside a bar block");
  }

  #[test]
  fn includes_resolve_beside_the_config_and_match_wildcards() {
    let dir = std::env::temp_dir().join(format!("flinch-sway-{}", std::process::id()));
    let parts = dir.join("config.d");
    std::fs::create_dir_all(&parts).expect("temp folder");
    std::fs::write(parts.join("10-shots"), "bindsym Ctrl+Print exec shot\n").expect("write");
    std::fs::write(parts.join("20-more"), "bindsym $mod+p exec more\n").expect("write");
    std::fs::write(parts.join("readme.txt"), "bindsym Ctrl+q exec no\n").expect("write");
    let mut config = Config::default();
    config.read("set $mod Mod4\ninclude config.d/*0-*\n", Some(&dir), 0);
    let commands: Vec<&str> = config
      .bindings
      .iter()
      .map(|(_, command)| command.as_str())
      .collect();
    assert_eq!(commands, ["exec shot", "exec more"]);
    std::fs::remove_dir_all(&dir).expect("clean up");
  }

  #[test]
  fn wildcards_and_environment_expand_like_a_shell() {
    assert!(wildcard_matches("*", "50-systemd-user.conf"));
    assert!(wildcard_matches("*.conf", "a.conf"));
    assert!(wildcard_matches("a?c", "abc"));
    assert!(!wildcard_matches("*.conf", "a.conf.bak"));
    assert!(wildcard_matches("*a*b", "xxaxxb"));
    let home = std::env::var("HOME").unwrap_or_default();
    assert_eq!(expand_environment("$HOME/x"), format!("{home}/x"));
    assert_eq!(expand_environment("${HOME}/x"), format!("{home}/x"));
    assert_eq!(expand_environment("$/x"), "$/x");
  }
}
