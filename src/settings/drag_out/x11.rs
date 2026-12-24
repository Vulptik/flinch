//! XDND's source side. The History window keeps the pointer (X11 grabs it for the pressed window
//! until the button goes up), so the drag needs no grab of its own: a worker with its own connection
//! follows the pointer, tells the window under it what is dragged, and hands the file over on
//! release.

use flinch_settings::slint::{self, ComponentHandle, winit_030::WinitWindowAccessor};
use flinch_settings::ui::RecentCapturesWindow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
  AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, KeyButMask,
  PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window,
  WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// The newest protocol version, and the oldest that names an action (`XdndActionCopy` needs 2; no
/// app in use speaks less than 3).
const VERSION: u32 = 5;
const OLDEST: u32 = 3;
const TICK: Duration = Duration::from_millis(10);
/// How long a target may take to fetch the file's name after the drop.
const FINISH_LIMIT: Duration = Duration::from_secs(10);

x11rb::atom_manager! {
  Atoms: AtomsCookie {
    XdndAware, XdndProxy, XdndEnter, XdndPosition, XdndStatus, XdndLeave, XdndDrop, XdndFinished,
    XdndSelection, XdndActionCopy, TARGETS,
    URI_LIST: b"text/uri-list",
    STAMP: b"_FLINCH_DRAG_TIME",
  }
}

/// The drag under way, which Esc cancels.
static CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

pub(super) fn start(window: &RecentCapturesWindow, path: &Path) -> Result<(), String> {
  let own = native_window(window).ok_or("History has no X11 window")?;
  let list = super::uri_list(path)?;
  let cancel = Arc::new(AtomicBool::new(false));
  *CANCEL.lock().unwrap_or_else(PoisonError::into_inner) = Some(cancel.clone());
  std::thread::Builder::new()
    .name("capture-drag".into())
    .spawn(move || {
      let result = drag(own, &list, &cancel).map_err(|error| format!("{error:#}"));
      if let Err(error) =
        slint::invoke_from_event_loop(move || super::super::recent_window::drag_ended(result))
      {
        tracing::debug!(%error, "Cannot report the end of a drag");
      }
    })
    .map(drop)
    .map_err(|error| error.to_string())
}

pub(super) fn cancel() {
  if let Some(cancel) = &*CANCEL.lock().unwrap_or_else(PoisonError::into_inner) {
    cancel.store(true, Ordering::Release);
  }
}

fn native_window(window: &RecentCapturesWindow) -> Option<Window> {
  use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
  let handle = window
    .window()
    .with_winit_window(|window| window.window_handle().map(|handle| handle.as_raw()));
  match handle {
    Some(Ok(RawWindowHandle::Xlib(handle))) => u32::try_from(handle.window).ok(),
    Some(Ok(RawWindowHandle::Xcb(handle))) => Some(handle.window.get()),
    _ => None,
  }
}

/// A window that takes drops, and where its messages go: itself, or its proxy (some desktops' file
/// managers take drops on the wallpaper that way).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
  window: Window,
  receiver: Window,
  version: u32,
}

/// The target under the pointer and what it last answered.
struct Over {
  target: Target,
  /// A position was sent and not answered yet; the next one waits for the answer.
  waiting: bool,
  accepts: bool,
  sent: Option<(i16, i16)>,
}

struct Source<'a> {
  connection: &'a RustConnection,
  atoms: Atoms,
  root: Window,
  /// Owns the selection the target reads the file's name from.
  window: Window,
  list: &'a str,
  /// The X server's clock, which targets match their request with.
  time: u32,
  over: Option<Over>,
  finished: bool,
}

/// Follows the pointer until the left button goes up, and drops on what is under it then.
fn drag(own: Window, list: &str, cancel: &AtomicBool) -> anyhow::Result<()> {
  let (connection, number) = x11rb::connect(None)?;
  let root = connection
    .setup()
    .roots
    .get(number)
    .ok_or_else(|| anyhow::anyhow!("The X display has no screen {number}"))?
    .root;
  let atoms = Atoms::new(&connection)?.reply()?;
  let window = connection.generate_id()?;
  connection.create_window(
    0,
    window,
    root,
    -1,
    -1,
    1,
    1,
    0,
    WindowClass::INPUT_ONLY,
    0,
    &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
  )?;
  let mut source = Source {
    connection: &connection,
    atoms,
    root,
    window,
    list,
    time: 0,
    over: None,
    finished: false,
  };
  source.read_clock()?;
  connection.set_selection_owner(window, atoms.XdndSelection, source.time)?;
  loop {
    source.answer()?;
    let pointer = connection.query_pointer(root)?.reply()?;
    if cancel.load(Ordering::Acquire) {
      return source.abandon();
    }
    if !pointer.mask.contains(KeyButMask::BUTTON1) {
      return source.drop_at(own, (pointer.root_x, pointer.root_y));
    }
    source.follow(own, (pointer.root_x, pointer.root_y))?;
    connection.flush()?;
    std::thread::sleep(TICK);
  }
}

impl Source<'_> {
  /// Asks the server for its time, by changing a property of our own window.
  fn read_clock(&mut self) -> anyhow::Result<()> {
    self.stamp()?;
    self.connection.flush()?;
    let started = Instant::now();
    while self.time == 0 {
      anyhow::ensure!(
        started.elapsed() < Duration::from_secs(2),
        "The X display did not tell its time"
      );
      self.answer()?;
      std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
  }

  fn stamp(&self) -> anyhow::Result<()> {
    self.connection.change_property8(
      PropMode::REPLACE,
      self.window,
      self.atoms.STAMP,
      AtomEnum::STRING,
      &[],
    )?;
    Ok(())
  }

  /// Handles what the server and the target sent.
  fn answer(&mut self) -> anyhow::Result<()> {
    while let Some(event) = self.connection.poll_for_event()? {
      match event {
        Event::PropertyNotify(event) if event.window == self.window => self.time = event.time,
        Event::SelectionRequest(request) => self.hand_over(&request)?,
        Event::ClientMessage(message) if message.format == 32 => {
          let data = message.data.as_data32();
          if message.type_ == self.atoms.XdndFinished {
            self.finished = true;
          } else if message.type_ == self.atoms.XdndStatus
            && let Some(over) = &mut self.over
            && over.target.window == data[0]
          {
            over.waiting = false;
            over.accepts = data[1] & 1 != 0;
          }
        },
        // A target that closes mid-drag only makes requests to it fail.
        Event::Error(error) => tracing::debug!(?error, "X11 error during a drag"),
        _ => {},
      }
    }
    Ok(())
  }

  /// Gives a target the file's name, or the formats it can ask for.
  fn hand_over(&self, request: &SelectionRequestEvent) -> anyhow::Result<()> {
    // An old client names no property and expects its target's name used.
    let property = if request.property == x11rb::NONE {
      request.target
    } else {
      request.property
    };
    let answered = if request.selection != self.atoms.XdndSelection {
      false
    } else if request.target == self.atoms.URI_LIST {
      self.connection.change_property8(
        PropMode::REPLACE,
        request.requestor,
        property,
        self.atoms.URI_LIST,
        self.list.as_bytes(),
      )?;
      true
    } else if request.target == self.atoms.TARGETS {
      self.connection.change_property32(
        PropMode::REPLACE,
        request.requestor,
        property,
        AtomEnum::ATOM,
        &[self.atoms.TARGETS, self.atoms.URI_LIST],
      )?;
      true
    } else {
      false
    };
    self.connection.send_event(
      false,
      request.requestor,
      EventMask::NO_EVENT,
      SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: request.time,
        requestor: request.requestor,
        selection: request.selection,
        target: request.target,
        property: if answered { property } else { x11rb::NONE },
      },
    )?;
    self.connection.flush()?;
    Ok(())
  }

  /// Tells the window under the pointer about the drag, and the one it left that it is gone.
  fn follow(&mut self, own: Window, (x, y): (i16, i16)) -> anyhow::Result<()> {
    let target = self.target_under(own)?;
    if self.over.as_ref().map(|over| over.target) != target {
      self.leave()?;
      if let Some(target) = target {
        self.send(
          target,
          self.atoms.XdndEnter,
          [target.version << 24, self.atoms.URI_LIST, 0, 0],
        )?;
        self.over = Some(Over {
          target,
          waiting: false,
          accepts: false,
          sent: None,
        });
      }
    }
    self.stamp()?;
    let Some(over) = &mut self.over else {
      return Ok(());
    };
    if over.waiting || over.sent == Some((x, y)) {
      return Ok(());
    }
    over.waiting = true;
    over.sent = Some((x, y));
    let target = over.target;
    let place = (u32::from(x as u16) << 16) | u32::from(y as u16);
    self.send(
      target,
      self.atoms.XdndPosition,
      [0, place, self.time, self.atoms.XdndActionCopy],
    )
  }

  /// Ends without a drop. The server drops what a closing connection sent last unless it was read,
  /// and a target that never hears of the end would keep showing a drop, so this waits for it.
  fn abandon(&mut self) -> anyhow::Result<()> {
    self.leave()?;
    self.connection.sync()?;
    Ok(())
  }

  fn leave(&mut self) -> anyhow::Result<()> {
    match self.over.take() {
      Some(over) => self.send(over.target, self.atoms.XdndLeave, [0; 4]),
      None => Ok(()),
    }
  }

  /// The button went up at `place`: drops when the target there says it takes the file.
  fn drop_at(mut self, own: Window, place: (i16, i16)) -> anyhow::Result<()> {
    self.settle()?;
    self.follow(own, place)?;
    self.settle()?;
    let Some(over) = self.over.as_ref().filter(|over| over.accepts) else {
      return self.abandon();
    };
    self.send(over.target, self.atoms.XdndDrop, [0, self.time, 0, 0])?;
    self.connection.flush()?;
    let dropped = Instant::now();
    while !self.finished && dropped.elapsed() < FINISH_LIMIT {
      self.answer()?;
      std::thread::sleep(Duration::from_millis(2));
    }
    if !self.finished {
      tracing::debug!("The drop target never said it was done");
    }
    Ok(())
  }

  /// Waits a moment for the target's answer to the last position.
  fn settle(&mut self) -> anyhow::Result<()> {
    self.connection.flush()?;
    let asked = Instant::now();
    while self.over.as_ref().is_some_and(|over| over.waiting)
      && asked.elapsed() < Duration::from_secs(1)
    {
      self.answer()?;
      std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
  }

  fn send(&self, target: Target, kind: u32, [a, b, c, d]: [u32; 4]) -> anyhow::Result<()> {
    self.connection.send_event(
      false,
      target.receiver,
      EventMask::NO_EVENT,
      ClientMessageEvent::new(32, target.window, kind, [self.window, a, b, c, d]),
    )?;
    Ok(())
  }

  /// The first window from the root down to the pointer that takes drops, leaving out History itself.
  fn target_under(&self, own: Window) -> anyhow::Result<Option<Target>> {
    let mut window = self.root;
    loop {
      if window == own {
        return Ok(None);
      }
      if let Some(target) = self.target(window) {
        return Ok(Some(target));
      }
      // A window can close between two questions; then nothing is under the pointer this time.
      let Ok(pointer) = self.connection.query_pointer(window)?.reply() else {
        return Ok(None);
      };
      if pointer.child == x11rb::NONE {
        return Ok(None);
      }
      window = pointer.child;
    }
  }

  fn target(&self, window: Window) -> Option<Target> {
    // A proxy counts only when it names itself: a leftover property names a window long gone.
    let receiver = self
      .number(window, self.atoms.XdndProxy, AtomEnum::WINDOW)
      .filter(|proxy| self.number(*proxy, self.atoms.XdndProxy, AtomEnum::WINDOW) == Some(*proxy))
      .unwrap_or(window);
    let version = self.number(receiver, self.atoms.XdndAware, AtomEnum::ATOM)?;
    (version >= OLDEST).then(|| Target {
      window,
      receiver,
      version: version.min(VERSION),
    })
  }

  fn number(&self, window: Window, property: u32, kind: AtomEnum) -> Option<u32> {
    self
      .connection
      .get_property(false, window, property, kind, 0, 1)
      .ok()?
      .reply()
      .ok()?
      .value32()?
      .next()
  }
}

#[cfg(test)]
#[path = "x11_tests.rs"]
mod tests;
