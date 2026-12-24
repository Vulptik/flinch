use super::*;
use x11rb::protocol::xproto::Atom;

/// A drop target on its own connection, as another app's window.
struct Receiver {
  connection: RustConnection,
  atoms: Atoms,
  window: Window,
  accepts: bool,
}

impl Receiver {
  fn new(accepts: bool) -> Self {
    let (connection, number) = x11rb::connect(None).unwrap();
    let atoms = Atoms::new(&connection).unwrap().reply().unwrap();
    let root = connection.setup().roots[number].root;
    let window = connection.generate_id().unwrap();
    let look = CreateWindowAux::new()
      .override_redirect(1)
      .event_mask(EventMask::BUTTON_PRESS);
    connection
      .create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        100,
        100,
        200,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &look,
      )
      .unwrap();
    connection
      .change_property32(
        PropMode::REPLACE,
        window,
        atoms.XdndAware,
        AtomEnum::ATOM,
        &[5],
      )
      .unwrap();
    connection.map_window(window).unwrap();
    connection.sync().unwrap();
    Self {
      connection,
      atoms,
      window,
      accepts,
    }
  }

  fn tell(&self, source: Window, kind: Atom, data: [u32; 5]) {
    let message = ClientMessageEvent::new(32, source, kind, data);
    self
      .connection
      .send_event(false, source, EventMask::NO_EVENT, message)
      .unwrap();
    self.connection.flush().unwrap();
  }

  /// Takes part in one drag; returns the messages it got and the data dropped on it.
  fn run(&self, over: &AtomicBool) -> (Vec<&'static str>, Option<String>) {
    let mut seen = Vec::new();
    let mut dropped = None;
    let mut source = x11rb::NONE;
    while !over.load(Ordering::Acquire) {
      let Some(event) = self.connection.poll_for_event().unwrap() else {
        std::thread::sleep(Duration::from_millis(1));
        continue;
      };
      match event {
        Event::ClientMessage(message) => {
          let data = message.data.as_data32();
          source = data[0];
          if message.type_ == self.atoms.XdndEnter {
            assert_eq!((data[1] >> 24, data[2]), (5, self.atoms.URI_LIST));
            seen.push("enter");
          } else if message.type_ == self.atoms.XdndPosition {
            assert_eq!(data[4], self.atoms.XdndActionCopy);
            if seen.last() != Some(&"position") {
              seen.push("position");
            }
            let accepts = u32::from(self.accepts);
            self.tell(
              source,
              self.atoms.XdndStatus,
              [self.window, accepts, 0, 0, self.atoms.XdndActionCopy],
            );
          } else if message.type_ == self.atoms.XdndLeave {
            seen.push("leave");
          } else if message.type_ == self.atoms.XdndDrop {
            seen.push("drop");
            self
              .connection
              .convert_selection(
                self.window,
                self.atoms.XdndSelection,
                self.atoms.URI_LIST,
                self.atoms.STAMP,
                data[2],
              )
              .unwrap();
            self.connection.flush().unwrap();
          }
        },
        Event::SelectionNotify(notice) => {
          assert_eq!(notice.property, self.atoms.STAMP);
          let value = self
            .connection
            .get_property(true, self.window, notice.property, AtomEnum::ANY, 0, 1024)
            .unwrap()
            .reply()
            .unwrap()
            .value;
          dropped = Some(String::from_utf8(value).unwrap());
          self.tell(
            source,
            self.atoms.XdndFinished,
            [self.window, 1, self.atoms.XdndActionCopy, 0, 0],
          );
        },
        _ => {},
      }
    }
    (seen, dropped)
  }
}

fn pointer(arguments: &[&str]) {
  let status = std::process::Command::new("xdotool")
    .args(arguments)
    .status()
    .unwrap();
  assert!(status.success());
  std::thread::sleep(Duration::from_millis(150));
}

/// Drags from (400, 400) onto a target at (100, 100), then lets go or cancels.
fn drag_over(accepts: bool, own: bool, cancelled: bool) -> (Vec<&'static str>, Option<String>) {
  let receiver = Receiver::new(accepts);
  let window = if own { receiver.window } else { x11rb::NONE };
  let (over, cancel) = (AtomicBool::new(false), AtomicBool::new(false));
  std::thread::scope(|scope| {
    let received = scope.spawn(|| receiver.run(&over));
    pointer(&["mousemove", "400", "400", "mousedown", "1"]);
    let dragged = scope.spawn(|| drag(window, "file:///tmp/a%20b.png\r\n", &cancel));
    pointer(&["mousemove", "150", "150"]);
    pointer(&["mousemove", "160", "170"]);
    if cancelled {
      cancel.store(true, Ordering::Release);
      std::thread::sleep(Duration::from_millis(100));
    }
    pointer(&["mouseup", "1"]);
    dragged.join().unwrap().unwrap();
    // What the drag sent last is still on its way.
    std::thread::sleep(Duration::from_millis(100));
    over.store(true, Ordering::Release);
    received.join().unwrap()
  })
}

/// Run it on Xvfb (it shows a window and moves the pointer):
/// `DISPLAY=:99 cargo test -p flinch --lib drag_out::x11 -- --ignored`.
#[test]
#[ignore = "shows a window and presses the pointer on the X display (Xvfb)"]
fn a_drag_hands_the_file_to_the_window_it_ends_on() {
  let (seen, dropped) = drag_over(true, false, false);
  assert_eq!(seen, ["enter", "position", "drop"]);
  assert_eq!(dropped.as_deref(), Some("file:///tmp/a%20b.png\r\n"));
  for (accepts, cancelled) in [(false, false), (true, true)] {
    let (seen, dropped) = drag_over(accepts, false, cancelled);
    assert_eq!(seen, ["enter", "position", "leave"]);
    assert_eq!(dropped, None);
  }
  let (seen, _) = drag_over(true, true, false);
  assert!(seen.is_empty(), "History takes no drop of its own");
}
