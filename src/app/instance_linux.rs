//! Single instance on Linux: an exclusive lock on a file in the user's runtime directory, released
//! when the instance shuts down or exits, and a socket beside it for later launches. A later launch
//! tells the running instance what it was started for and exits: a hotkey press GNOME forwarded
//! (`flinch --hotkey <id>`), a desktop action from the dock or app grid (`flinch --action <id>`),
//! or otherwise to show its settings, as a second launch does on Windows. A login launch
//! (`flinch --background`) asks for nothing.
//!
//! Desktops without a tray host (stock GNOME) would leave a fresh launch with nothing on screen,
//! so a plain first launch there opens settings. Inside Flatpak, a plain launch also opens settings
//! until the desktop has granted screenshot access, which it asks for only while Flinch has focus.

use std::{
  fs::{File, OpenOptions, TryLockError},
  io::{Read, Write},
  os::unix::net::{UnixListener, UnixStream},
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  time::Duration,
};

use anyhow::Context;

use super::desktop_entry::APP_ID as IDENTIFIER;
/// Longest message a later launch sends.
const MESSAGE_LIMIT: usize = 64;
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long settings gets to open and take focus before the screenshot access request.
const SETTINGS_SETTLE: Duration = Duration::from_secs(2);

/// What a later launch asks the running instance to do.
#[derive(Debug, PartialEq, Eq)]
enum Request {
  Show,
  Hotkey(u32),
  Action(String),
  Background,
}

/// Tray actions a desktop entry may ask for; anything else is dropped.
pub(crate) const ACTIONS: [&str; 5] = [
  "screenshot",
  "capture-edit",
  "recent-window",
  "settings",
  "quit",
];
const ACTION_SWITCH: &str = "--action";
pub(crate) const BACKGROUND_SWITCH: &str = "--background";
/// The tray host every StatusNotifierItem tray registers with.
const TRAY_WATCHER: &str = "org.kde.StatusNotifierWatcher";

type ActionHandler = Box<dyn Fn(&str) + Send + Sync>;
static ACTION_HANDLER: std::sync::OnceLock<ActionHandler> = std::sync::OnceLock::new();

impl Request {
  /// The request this launch's command line makes.
  fn from_args(mut args: impl Iterator<Item = String>) -> Self {
    while let Some(arg) = args.next() {
      if arg == crate::app::hotkeys::HOTKEY_SWITCH
        && let Some(id) = args.next().and_then(|id| id.parse().ok())
      {
        return Self::Hotkey(id);
      }
      if arg == ACTION_SWITCH
        && let Some(id) = args.next().filter(|id| ACTIONS.contains(&id.as_str()))
      {
        return Self::Action(id);
      }
      if arg == BACKGROUND_SWITCH {
        return Self::Background;
      }
    }
    Self::Show
  }

  fn encode(&self) -> String {
    match self {
      Self::Show => "show\n".to_owned(),
      Self::Hotkey(id) => format!("hotkey {id}\n"),
      Self::Action(id) => format!("action {id}\n"),
      Self::Background => "background\n".to_owned(),
    }
  }

  /// Only these messages are accepted; anything else is dropped.
  fn decode(message: &str) -> Option<Self> {
    let message = message.trim_end_matches('\n');
    match message.split_once(' ') {
      None if message == "show" => Some(Self::Show),
      None if message == "background" => Some(Self::Background),
      Some(("hotkey", id)) => id.parse().ok().map(Self::Hotkey),
      Some(("action", id)) if ACTIONS.contains(&id) => Some(Self::Action(id.to_owned())),
      _ => None,
    }
  }
}

struct Owned {
  _lock: File,
  socket: PathBuf,
  stopped: Arc<AtomicBool>,
}

pub struct Instance(Mutex<Option<Owned>>);

impl Instance {
  pub fn acquire(
    suffix: &str,
    callback: impl Fn() + Send + Sync + 'static,
    _shutdown: impl Fn() -> Result<(), String> + Send + Sync + 'static,
  ) -> anyhow::Result<Option<Self>> {
    let directory = dirs::runtime_dir()
      .or_else(dirs::cache_dir)
      .context("No runtime directory for the single-instance lock")?;
    std::fs::create_dir_all(&directory)
      .with_context(|| format!("Create {}", directory.display()))?;
    let path = directory.join(format!("{IDENTIFIER}{suffix}.lock"));
    let socket = directory.join(format!("{IDENTIFIER}{suffix}.sock"));
    let file = OpenOptions::new()
      .create(true)
      .write(true)
      .truncate(false)
      .open(&path)
      .with_context(|| format!("Open {}", path.display()))?;
    match file.try_lock() {
      // Exit from the dock with Flinch not running: there is nothing to quit, so nothing starts.
      Ok(()) if matches!(Request::from_args(std::env::args().skip(1)), Request::Action(id) if id == "quit") => {
        Ok(None)
      },
      Ok(()) => {
        let stopped = Arc::new(AtomicBool::new(false));
        if let Err(error) = listen(&socket, stopped.clone(), callback) {
          tracing::warn!(
            error = %format!("{error:#}"),
            "Later Flinch launches cannot reach this instance"
          );
        }
        Ok(Some(Self(Mutex::new(Some(Owned {
          _lock: file,
          socket,
          stopped,
        })))))
      },
      Err(TryLockError::WouldBlock) => {
        let request = Request::from_args(std::env::args().skip(1));
        if request == Request::Background {
          return Ok(None);
        }
        if let Err(error) = send(&socket, &request) {
          tracing::warn!(
            error = %format!("{error:#}"),
            ?request,
            "Flinch is already running but did not take this launch's request"
          );
        }
        Ok(None)
      },
      Err(TryLockError::Error(error)) => {
        Err(error).with_context(|| format!("Lock {}", path.display()))
      },
    }
  }

  /// Stops taking requests and releases the lock so a new instance can start.
  pub fn shutdown(&self) {
    match self.0.lock() {
      Ok(mut owned) => {
        if let Some(owned) = owned.take() {
          owned.stopped.store(true, Ordering::Release);
          if let Err(error) = std::fs::remove_file(&owned.socket) {
            tracing::debug!(%error, "Instance socket was already gone");
          }
          // Wakes the listener so it sees the stop.
          drop(UnixStream::connect(&owned.socket));
        }
      },
      Err(error) => tracing::error!(%error, "Single-instance lock state poisoned"),
    }
  }
}

/// Hands this launch's request to the running instance before this launch opens logs or connects
/// to the display. False when no instance takes it, so startup goes on as usual.
pub fn forward(suffix: &str) -> bool {
  let request = Request::from_args(std::env::args().skip(1));
  // Only a bare launch means Show here; other switches (probes, tests) start up as usual. A login
  // launch is delivered too: the running instance ignores it, and this launch ends before it
  // opens a log.
  if request == Request::Show && std::env::args().len() > 1 {
    return false;
  }
  let Some(directory) = dirs::runtime_dir().or_else(dirs::cache_dir) else {
    return false;
  };
  send(
    &directory.join(format!("{IDENTIFIER}{suffix}.sock")),
    &request,
  )
  .is_ok()
}

/// Lets later launches run tray actions; set once the tray exists.
pub(crate) fn set_action_handler(handler: impl Fn(&str) + Send + Sync + 'static) {
  if ACTION_HANDLER.set(Box::new(handler)).is_err() {
    tracing::warn!("Desktop action handler was already set");
  }
}

/// Does what this first launch was started for: a desktop action runs once Flinch is up, and a
/// plain launch on a desktop with no tray host opens settings so Flinch is not left invisible.
pub(crate) fn first_launch(dispatch: impl Fn(&str) + Send + 'static) {
  match Request::from_args(std::env::args().skip(1)) {
    Request::Action(id) => dispatch(&id),
    Request::Show if !screenshot_access_granted() && screenshots_through_portal() => {
      // GNOME asks whether an app may take screenshots only while that app has focus, which a
      // hotkey screenshot over another app never has. So, until access is granted once, a plain
      // launch opens settings and asks then.
      dispatch("settings");
      request_screenshot_access();
    },
    Request::Show => {
      crate::app::runtime::spawn(async move {
        match tray_host_present().await {
          Ok(true) => {},
          Ok(false) => dispatch("settings"),
          Err(error) => tracing::debug!(%error, "Cannot tell whether a tray host is running"),
        }
      });
    },
    Request::Hotkey(_) | Request::Background => {},
  }
}

/// Flatpak always captures through the Screenshot portal, and so does every Wayland session whose
/// compositor does not let Flinch copy its outputs (GNOME); the portal files the permission under
/// Flinch's id (see `desktop_entry::portal_connection`).
fn screenshots_through_portal() -> bool {
  super::desktop_entry::sandboxed()
    || (std::env::var_os("WAYLAND_DISPLAY").is_some()
      && !crate::screenshot::platform::compositor_capture_available())
}

/// Marks that the Screenshot portal answered once; inside Flatpak the config directory is the
/// app's own, so the mark follows the app's permission.
fn screenshot_access_marker() -> Option<PathBuf> {
  dirs::config_dir().map(|config| config.join("flinch").join("screenshot-access"))
}

fn screenshot_access_granted() -> bool {
  screenshot_access_marker().is_some_and(|marker| marker.is_file())
}

/// Takes one throwaway screenshot once settings has had time to open and take focus, so the
/// desktop shows its permission dialog. The portal's file is deleted by the capture itself.
/// Refused or failed, the mark stays unset and the next plain launch asks again.
fn request_screenshot_access() {
  let asked = std::thread::Builder::new()
    .name("flinch-screenshot-access".into())
    .spawn(|| {
      std::thread::sleep(SETTINGS_SETTLE);
      match crate::screenshot::platform::request_access() {
        Ok(()) => {
          let written = screenshot_access_marker()
            .context("No config directory")
            .and_then(|marker| {
              if let Some(parent) = marker.parent() {
                std::fs::create_dir_all(parent)?;
              }
              std::fs::write(&marker, b"")?;
              Ok(())
            });
          match written {
            Ok(()) => tracing::info!("Screenshot access granted"),
            Err(error) => tracing::warn!(%error, "Cannot remember screenshot access"),
          }
        },
        Err(error) => {
          tracing::warn!(error = %format!("{error:#}"), "Screenshot access not granted")
        },
      }
    });
  if let Err(error) = asked {
    tracing::warn!(%error, "Cannot ask for screenshot access");
  }
}

async fn tray_host_present() -> anyhow::Result<bool> {
  let connection = zbus::Connection::session().await?;
  let reply = connection
    .call_method(
      Some("org.freedesktop.DBus"),
      "/org/freedesktop/DBus",
      Some("org.freedesktop.DBus"),
      "NameHasOwner",
      &(TRAY_WATCHER,),
    )
    .await?;
  Ok(reply.body().deserialize::<bool>()?)
}

/// Takes requests from later launches on a thread of its own. The socket lives in the user's
/// runtime directory, which only the user can reach.
fn listen(
  socket: &Path,
  stopped: Arc<AtomicBool>,
  show: impl Fn() + Send + Sync + 'static,
) -> anyhow::Result<()> {
  // Holding the lock means any socket file left here belongs to an instance that has ended.
  if socket.exists() {
    std::fs::remove_file(socket).with_context(|| format!("Remove {}", socket.display()))?;
  }
  let listener =
    UnixListener::bind(socket).with_context(|| format!("Listen on {}", socket.display()))?;
  std::thread::Builder::new()
    .name("flinch-instance".into())
    .spawn(move || {
      for stream in listener.incoming() {
        if stopped.load(Ordering::Acquire) {
          break;
        }
        let request = stream.map_err(anyhow::Error::from).and_then(receive);
        match request {
          Ok(Some(Request::Show)) => show(),
          Ok(Some(Request::Hotkey(id))) => crate::app::hotkeys::forwarded(id),
          Ok(Some(Request::Action(id))) => match ACTION_HANDLER.get() {
            Some(handler) => handler(&id),
            None => tracing::warn!(id, "A desktop action arrived before Flinch was ready"),
          },
          Ok(Some(Request::Background)) => {},
          Ok(None) => tracing::warn!("Dropped an unknown request from a later Flinch launch"),
          Err(error) => tracing::warn!(
            error = %format!("{error:#}"),
            "Cannot read a later Flinch launch's request"
          ),
        }
      }
    })
    .context("Start the instance listener")?;
  Ok(())
}

fn receive(mut stream: UnixStream) -> anyhow::Result<Option<Request>> {
  stream.set_read_timeout(Some(MESSAGE_TIMEOUT))?;
  let mut message = Vec::with_capacity(MESSAGE_LIMIT);
  (&mut stream)
    .take(MESSAGE_LIMIT as u64)
    .read_to_end(&mut message)?;
  Ok(std::str::from_utf8(&message).ok().and_then(Request::decode))
}

fn send(socket: &Path, request: &Request) -> anyhow::Result<()> {
  let mut stream =
    UnixStream::connect(socket).with_context(|| format!("Connect to {}", socket.display()))?;
  stream.set_write_timeout(Some(MESSAGE_TIMEOUT))?;
  stream.write_all(request.encode().as_bytes())?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn args(list: &[&str]) -> impl Iterator<Item = String> {
    list
      .iter()
      .map(|arg| (*arg).to_owned())
      .collect::<Vec<_>>()
      .into_iter()
  }

  #[test]
  fn launches_ask_for_a_hotkey_or_settings() {
    assert_eq!(
      Request::from_args(args(&["--hotkey", "42"])),
      Request::Hotkey(42)
    );
    assert_eq!(Request::from_args(args(&[])), Request::Show);
    assert_eq!(Request::from_args(args(&["--hotkey"])), Request::Show);
    assert_eq!(Request::from_args(args(&["--hotkey", "x"])), Request::Show);
    assert_eq!(
      Request::from_args(args(&["--action", "capture-edit"])),
      Request::Action("capture-edit".into())
    );
    assert_eq!(
      Request::from_args(args(&["--action", "quit"])),
      Request::Action("quit".into())
    );
    assert_eq!(
      Request::from_args(args(&["--action", "record"])),
      Request::Show,
      "an action the desktop entry does not offer is dropped"
    );
    assert_eq!(
      Request::from_args(args(&["--background"])),
      Request::Background
    );
  }

  #[test]
  fn only_known_messages_decode() {
    assert_eq!(Request::decode("action record\n"), None);
    assert_eq!(
      Request::decode("action quit\n"),
      Some(Request::Action("quit".into()))
    );
    for request in [
      Request::Show,
      Request::Hotkey(7),
      Request::Action("screenshot".into()),
      Request::Background,
    ] {
      assert_eq!(Request::decode(&request.encode()), Some(request));
    }
    assert_eq!(Request::decode("hotkey -1\n"), None);
    assert_eq!(Request::decode("quit\n"), None);
    assert_eq!(Request::decode("show extra\n"), None);
    assert_eq!(Request::decode(""), None);
  }

  #[test]
  fn a_request_reaches_the_listener() {
    let directory = tempfile::tempdir().expect("temp dir");
    let socket = directory.path().join("instance.sock");
    let (tx, rx) = std::sync::mpsc::channel();
    let stopped = Arc::new(AtomicBool::new(false));
    listen(&socket, stopped.clone(), move || {
      let _ = tx.send(());
    })
    .expect("listen");
    send(&socket, &Request::Show).expect("send");
    rx.recv_timeout(Duration::from_secs(2)).expect("shown");
    stopped.store(true, Ordering::Release);
    drop(UnixStream::connect(&socket));
  }
}
