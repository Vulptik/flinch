//! Pin to Screen on Linux. Each pin is a Wayland window of its own, drawn by Flinch, as the Windows
//! pin is a layered window of its own:
//!
//! - The screenshot shows at one capture pixel per screen pixel (fractional scales through
//!   `wp_fractional_scale` and `wp_viewporter`), with the Windows pin's outline and shadow
//!   (`pixels::compose`), outside which neither clicks nor the desktop's window edges count.
//! - The wheel zooms through the Windows steps, nearest pixel when enlarging and averaged when
//!   shrinking; Ctrl+wheel changes the opacity (by the compositor through `wp_alpha_modifier`
//!   where it offers it). The zoom or opacity label shows and fades as on Windows.
//! - Right-click (or the Menu key, or Shift+F10) opens the Windows pin's menu as a real popup
//!   (`xdg_popup`, `linux_menu.rs`) the desktop places at the pointer and keeps on screen.
//! - A drag hands the move to the desktop once the pointer travels a few pixels; a double-click
//!   or Esc closes the pin and Ctrl+C copies it.
//!
//! Every pin belongs to one host thread with its own Wayland connection; other threads queue a
//! request and wake it through a pipe. Wayland lets no app keep its window above others, choose or
//! change where it sits, or leave it out of the taskbar, so the desktop places each pin and the
//! user keeps one on top from its window menu (Alt+Space). For the same reason a zoom grows and
//! shrinks from the window's top-left corner rather than around the pointer, the arrow keys do not
//! move a pin, and Click-Through stays on Windows. Ctrl+wheel needs the pin to have the keyboard
//! (the desktop tells only that window which keys are down). Pins open and close with the desktop's
//! own window animations, and zoom and opacity change at once. Pins are kept in memory only, while
//! Flinch runs, and at most `MAX_PINS` at once.

#[path = "actions.rs"]
mod actions;
#[path = "linux_menu.rs"]
mod menu;
#[path = "pixels.rs"]
mod pixels;
#[path = "steps.rs"]
mod steps;

use std::borrow::Cow;
use std::ffi::c_char;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::{
  Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
  backend::ObjectId,
  delegate_noop,
  globals::{GlobalListContents, registry_queue_init},
  protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
  },
};
use wayland_protocols::wp::alpha_modifier::v1::client::{
  wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1, wp_alpha_modifier_v1::WpAlphaModifierV1,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
  wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
  wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
  wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
  wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
  wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::shell::client::{
  xdg_popup::{self, XdgPopup},
  xdg_positioner::{self, XdgPositioner},
  xdg_surface::{self, XdgSurface},
  xdg_toplevel::{self, XdgToplevel},
  xdg_wm_base::{self, XdgWmBase},
};

use crate::app::context::AppHandle;
use crate::overlay::palette;
use crate::overlay::recording_bar::{MeasureText, ToolbarCanvas};
use crate::overlay::skia_canvas::{self, Kit, SkiaCanvas};
use crate::overlay::text_style::TextStyle;
use crate::screenshot::annotations::RECT;
use actions::report;
pub(crate) use actions::{MAX_PINS, PinImage};
use menu::Command;
use steps::{OPACITIES, ZOOMS};

const START_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a fading label repaints.
const LABEL_TICK: Duration = Duration::from_millis(16);
/// The zoom or opacity label, like the selection's size label: inset from the image's corner.
const LABEL_INSET: i32 = 8;
const LABEL_HEIGHT: i32 = 36;
const LABEL_PADDING: i32 = 14;
/// How far the pointer travels with the button down, in logical pixels, before the desktop moves
/// the pin; less is a click.
const DRAG_THRESHOLD: f64 = 3.0;
/// A second click this soon and this close (logical pixels) is a double-click, as the Linux
/// desktops set it by default.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const DOUBLE_CLICK_DISTANCE: f64 = 4.0;
/// A wheel notch in `wl_pointer.axis_value120` units, and in the continuous axis units libinput
/// gives a notch (touchpads add up to notches).
const NOTCH_120: f64 = 120.0;
const NOTCH_CONTINUOUS: f64 = 15.0;
/// evdev buttons.
const BUTTON_LEFT: u32 = 0x110;
const BUTTON_RIGHT: u32 = 0x111;
/// The keysyms the pin reads.
mod key {
  pub(super) const ESCAPE: u32 = 0xff1b;
  pub(super) const RETURN: u32 = 0xff0d;
  pub(super) const KP_ENTER: u32 = 0xff8d;
  pub(super) const SPACE: u32 = 0x20;
  pub(super) const UP: u32 = 0xff52;
  pub(super) const DOWN: u32 = 0xff54;
  pub(super) const MENU: u32 = 0xff67;
  pub(super) const F10: u32 = 0xffc7;
  pub(super) const LOWER_C: u32 = 0x63;
  pub(super) const UPPER_C: u32 = 0x43;
}

enum Request {
  Open { app: AppHandle, image: PinImage },
}

struct Host {
  requests: mpsc::Sender<Request>,
  wake: OwnedFd,
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
  match mutex.lock() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  }
}

/// Pins an image. A failure is reported to the user; the pin simply does not appear.
pub(crate) fn open(app: &AppHandle, image: PinImage) {
  let request = Request::Open {
    app: app.clone(),
    image,
  };
  if let Err(error) = submit(request) {
    tracing::error!(error = %format!("{error:#}"), "Cannot pin the screenshot");
    report(app, "notification_error_pin");
  }
}

fn submit(request: Request) -> Result<()> {
  let mut host = lock(&HOST);
  let mut request = Some(request);
  // A host thread that ended (its Wayland connection was lost) is replaced once.
  for _ in 0..2 {
    if host.is_none() {
      *host = Some(start()?);
    }
    let Some(current) = host.as_ref() else {
      continue;
    };
    let Some(pending) = request.take() else {
      return Ok(());
    };
    match current.requests.send(pending) {
      Ok(()) => {
        // A full pipe already holds a wakeup.
        let _ = rustix::io::write(&current.wake, &[1]);
        return Ok(());
      },
      Err(mpsc::SendError(returned)) => {
        request = Some(returned);
        *host = None;
      },
    }
  }
  bail!("The pin thread keeps stopping")
}

fn start() -> Result<Host> {
  let (reader, writer) =
    rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
      .context("Cannot open the pin thread's wakeup pipe")?;
  let (requests, receiver) = mpsc::channel();
  let (started, ready) = mpsc::sync_channel(1);
  std::thread::Builder::new()
    .name("flinch-pins".into())
    .spawn(move || match Shell::connect() {
      Ok(mut shell) => {
        if started.send(Ok(())).is_ok() {
          shell.run(&receiver, &reader);
        }
      },
      Err(error) => {
        let _ = started.send(Err(error));
      },
    })
    .context("Cannot start the pin thread")?;
  ready
    .recv_timeout(START_TIMEOUT)
    .map_err(|error| anyhow!("The pin thread did not start: {error}"))??;
  Ok(Host {
    requests,
    wake: writer,
  })
}

/// Which of the host's surfaces an event is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
  Pin(u64),
  Menu,
}

/// What arrives on the event queue, handled in order once it is read.
enum Event {
  Configure {
    target: Target,
    serial: u32,
  },
  Close(u64),
  PopupDone,
  /// Physical pixels per logical pixel the compositor wants the surface drawn at.
  Scale {
    target: Target,
    scale: f64,
    /// From `wp_fractional_scale`, not the surface's integer buffer scale.
    fractional: bool,
  },
  PointerEnter {
    surface: ObjectId,
    serial: u32,
    at: (f64, f64),
  },
  PointerLeave,
  PointerMotion {
    at: (f64, f64),
  },
  Button {
    serial: u32,
    button: u32,
    pressed: bool,
  },
  /// Vertical scrolling: whole notches in value120 units, or continuous axis units.
  Wheel {
    discrete: Option<f64>,
    continuous: f64,
  },
  Keymap {
    fd: OwnedFd,
    size: u32,
  },
  KeyboardEnter {
    surface: ObjectId,
  },
  KeyboardLeave,
  Key {
    serial: u32,
    key: u32,
  },
  Modifiers {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
  },
}

#[derive(Default)]
struct State {
  events: Vec<Event>,
  /// Whether the seat has a pointer and a keyboard now.
  seat_pointer: bool,
  seat_keyboard: bool,
  /// Vertical scrolling in the pointer frame being read.
  wheel_discrete: Option<f64>,
  wheel_continuous: f64,
  pointer_version: u32,
}

/// A buffer the surface shows; `busy` while the compositor reads it.
struct Frame {
  buffer: wl_buffer::WlBuffer,
  memory: memmap2::MmapMut,
  size: (i32, i32),
  busy: Arc<AtomicBool>,
}

/// Up to two buffers a surface takes turns with.
#[derive(Default)]
struct Frames {
  frames: Vec<Frame>,
}

impl Frames {
  /// A buffer of `size` the compositor is not reading, or `None` when both still show.
  fn next(
    &mut self,
    shm: &wl_shm::WlShm,
    handle: &QueueHandle<State>,
    size: (i32, i32),
  ) -> Result<Option<&mut Frame>> {
    if self.frames.iter().any(|frame| frame.size != size) {
      self.destroy();
    }
    let index = match self
      .frames
      .iter()
      .position(|frame| !frame.busy.load(Ordering::Acquire))
    {
      Some(index) => index,
      None if self.frames.len() < 2 => {
        let busy = Arc::new(AtomicBool::new(false));
        let stride = size.0 as u32 * 4;
        let (buffer, memory) = crate::wayland_shm::shm_buffer(
          shm,
          handle,
          "flinch-pin",
          wl_shm::Format::Argb8888,
          (size.0 as u32, size.1 as u32, stride),
          Arc::clone(&busy),
        )?;
        self.frames.push(Frame {
          buffer,
          memory,
          size,
          busy,
        });
        self.frames.len() - 1
      },
      None => return Ok(None),
    };
    Ok(self.frames.get_mut(index))
  }

  fn destroy(&mut self) {
    for frame in self.frames.drain(..) {
      frame.buffer.destroy();
    }
  }
}

/// Shows `frame` on `surface`.
fn present(surface: &wl_surface::WlSurface, frame: &Frame) {
  frame.busy.store(true, Ordering::Release);
  surface.attach(Some(&frame.buffer), 0, 0);
  surface.damage_buffer(0, 0, frame.size.0, frame.size.1);
}

/// A surface's size: logical pixels to hold `pixels` physical ones at `scale`, and the buffer
/// that covers them pixel for pixel (a little larger than `pixels` where the scale does not
/// divide it; the rest stays transparent).
fn fit(pixels: (i32, i32), scale: f64) -> ((i32, i32), (i32, i32)) {
  let logical = |value: i32| ((f64::from(value) / scale).ceil() as i32).max(1);
  let size = (logical(pixels.0), logical(pixels.1));
  let buffer = |value: i32| (f64::from(value) * scale).round() as i32;
  (size, (buffer(size.0), buffer(size.1)))
}

/// Sizes a surface's content: through its viewport at any scale, else by an integer buffer scale.
fn set_scale(
  surface: &wl_surface::WlSurface,
  viewport: Option<&WpViewport>,
  scale: f64,
  logical: (i32, i32),
) {
  match viewport {
    Some(viewport) => {
      surface.set_buffer_scale(1);
      viewport.set_destination(logical.0, logical.1);
    },
    None => surface.set_buffer_scale(scale.round().max(1.0) as i32),
  }
}

/// The zoom or opacity label: a subsurface over the image's corner, so its fade repaints only it.
struct Label {
  surface: wl_surface::WlSurface,
  subsurface: wl_subsurface::WlSubsurface,
  viewport: Option<WpViewport>,
  frames: Frames,
  text: String,
  since: Option<Instant>,
  shown: bool,
}

struct Pin {
  id: u64,
  app: AppHandle,
  lang: String,
  image: PinImage,
  surface: wl_surface::WlSurface,
  xdg: XdgSurface,
  toplevel: XdgToplevel,
  viewport: Option<WpViewport>,
  fraction: Option<WpFractionalScaleV1>,
  alpha: Option<WpAlphaModifierSurfaceV1>,
  label: Label,
  frames: Frames,
  scale: f64,
  zoom: usize,
  opacity: usize,
  configured: bool,
  /// What the shown buffer was painted for: zoom, scale, and opacity when the compositor does
  /// not apply it.
  painted: Option<(usize, u64, usize)>,
  /// The image's place in the window, logical: its window geometry.
  geometry: (i32, i32, i32, i32),
}

impl Pin {
  fn destroy(mut self) {
    self.label.frames.destroy();
    if let Some(viewport) = self.label.viewport.take() {
      viewport.destroy();
    }
    self.label.subsurface.destroy();
    self.label.surface.destroy();
    if let Some(alpha) = self.alpha.take() {
      alpha.destroy();
    }
    if let Some(viewport) = self.viewport.take() {
      viewport.destroy();
    }
    if let Some(fraction) = self.fraction.take() {
      fraction.destroy();
    }
    self.toplevel.destroy();
    self.xdg.destroy();
    self.surface.destroy();
    self.frames.destroy();
  }

  /// The opacity the label and, without the compositor's help, the image are drawn at.
  fn alpha_value(&self) -> f32 {
    f32::from(OPACITIES[self.opacity]) / 100.0
  }
}

/// The open menu: its popup, the pin it belongs to, and the row under the pointer or keys.
struct Menu {
  pin: u64,
  surface: wl_surface::WlSurface,
  xdg: XdgSurface,
  popup: XdgPopup,
  viewport: Option<WpViewport>,
  frames: Frames,
  layout: menu::Layout,
  scale: f64,
  hovered: Option<usize>,
  /// A release activates a row only after the pointer moved over the menu or pressed on it, so
  /// releasing the button that opened it does nothing.
  armed: bool,
  configured: bool,
  dirty: bool,
}

impl Menu {
  fn destroy(mut self) {
    if let Some(viewport) = self.viewport.take() {
      viewport.destroy();
    }
    self.popup.destroy();
    self.xdg.destroy();
    self.surface.destroy();
    self.frames.destroy();
  }
}

/// A left press on a pin: a click, unless the pointer travels far enough to move the pin.
struct Press {
  pin: u64,
  serial: u32,
  at: (f64, f64),
}

/// The keyboard's layout through libxkbcommon, as winit reads it.
struct Keys {
  xkb: &'static xkbcommon_dl::XkbCommon,
  context: *mut xkbcommon_dl::xkb_context,
  keymap: *mut xkbcommon_dl::xkb_keymap,
  state: *mut xkbcommon_dl::xkb_state,
}

impl Keys {
  fn new(fd: OwnedFd, size: u32) -> Result<Self> {
    use xkbcommon_dl::{
      xkb_context_flags::XKB_CONTEXT_NO_FLAGS,
      xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
      xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
    };
    let xkb = xkbcommon_dl::xkbcommon_option().ok_or_else(|| anyhow!("No libxkbcommon"))?;
    // SAFETY: the compositor's keymap file, mapped privately and read only, as the protocol asks.
    let map = unsafe {
      memmap2::MmapOptions::new()
        .len(size as usize)
        .map_copy_read_only(&std::fs::File::from(fd))
    }
    .context("Cannot read the keymap")?;
    if map.last() != Some(&0) {
      bail!("The keymap is not a C string");
    }
    // SAFETY: plain libxkbcommon calls; every object is checked and released on failure or drop.
    unsafe {
      let context = (xkb.xkb_context_new)(XKB_CONTEXT_NO_FLAGS);
      if context.is_null() {
        bail!("Cannot start libxkbcommon");
      }
      let keymap = (xkb.xkb_keymap_new_from_string)(
        context,
        map.as_ptr().cast::<c_char>(),
        XKB_KEYMAP_FORMAT_TEXT_V1,
        XKB_KEYMAP_COMPILE_NO_FLAGS,
      );
      if keymap.is_null() {
        (xkb.xkb_context_unref)(context);
        bail!("Cannot compile the keymap");
      }
      let state = (xkb.xkb_state_new)(keymap);
      if state.is_null() {
        (xkb.xkb_keymap_unref)(keymap);
        (xkb.xkb_context_unref)(context);
        bail!("Cannot follow the keyboard");
      }
      Ok(Self {
        xkb,
        context,
        keymap,
        state,
      })
    }
  }

  fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
    // SAFETY: this keyboard's live state.
    unsafe {
      (self.xkb.xkb_state_update_mask)(self.state, depressed, latched, locked, 0, 0, group)
    };
  }

  /// The keysym evdev key `key` gives now.
  fn sym(&self, key: u32) -> u32 {
    // SAFETY: this keyboard's live state; xkb keycodes are evdev's plus 8.
    unsafe { (self.xkb.xkb_state_key_get_one_sym)(self.state, key + 8) }
  }

  fn active(&self, name: &[u8]) -> bool {
    // SAFETY: this keyboard's live state and a NUL-terminated modifier name.
    unsafe {
      (self.xkb.xkb_state_mod_name_is_active)(
        self.state,
        name.as_ptr().cast::<c_char>(),
        xkbcommon_dl::xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
      ) > 0
    }
  }
}

impl Drop for Keys {
  fn drop(&mut self) {
    // SAFETY: the objects this value made, released once.
    unsafe {
      (self.xkb.xkb_state_unref)(self.state);
      (self.xkb.xkb_keymap_unref)(self.keymap);
      (self.xkb.xkb_context_unref)(self.context);
    }
  }
}

/// The host thread's connection, its globals, and every pin.
struct Shell {
  connection: Connection,
  queue: EventQueue<State>,
  handle: QueueHandle<State>,
  state: State,
  compositor: wl_compositor::WlCompositor,
  subcompositor: wl_subcompositor::WlSubcompositor,
  shm: wl_shm::WlShm,
  wm: XdgWmBase,
  viewporter: Option<WpViewporter>,
  fractions: Option<WpFractionalScaleManagerV1>,
  alphas: Option<WpAlphaModifierV1>,
  shapes: Option<WpCursorShapeManagerV1>,
  seat: Option<wl_seat::WlSeat>,
  pointer: Option<wl_pointer::WlPointer>,
  keyboard: Option<wl_keyboard::WlKeyboard>,
  cursor: Option<WpCursorShapeDeviceV1>,
  keys: Option<Keys>,
  kit: Kit,
  pins: Vec<Pin>,
  menu: Option<Menu>,
  next_id: u64,
  /// The surface under the pointer and the pointer's place on it, logical.
  hover: Option<(Target, (f64, f64))>,
  focus: Option<Target>,
  press: Option<Press>,
  last_click: Option<(u64, Instant, (f64, f64))>,
  scrolled: f64,
}

impl Shell {
  fn connect() -> Result<Self> {
    let connection = Connection::connect_to_env().context("No Wayland session")?;
    let (globals, queue) =
      registry_queue_init::<State>(&connection).context("Cannot list the Wayland globals")?;
    let handle = queue.handle();
    let compositor = globals
      .bind(&handle, 4..=6, ())
      .context("No Wayland compositor")?;
    let subcompositor = globals
      .bind(&handle, 1..=1, ())
      .context("No Wayland subsurfaces")?;
    let shm = globals
      .bind(&handle, 1..=1, ())
      .context("No shared memory")?;
    let wm = globals
      .bind(&handle, 1..=6, ())
      .context("No xdg-shell windows")?;
    let viewporter = globals.bind(&handle, 1..=1, ()).ok();
    // Fractional scales need a viewport to size the surface.
    let fractions = viewporter
      .as_ref()
      .and_then(|_| globals.bind(&handle, 1..=1, ()).ok());
    let alphas = globals.bind(&handle, 1..=1, ()).ok();
    let shapes = globals.bind(&handle, 1..=1, ()).ok();
    let seat = globals.bind(&handle, 1..=9, ()).ok();
    let mut shell = Self {
      connection,
      queue,
      handle,
      state: State::default(),
      compositor,
      subcompositor,
      shm,
      wm,
      viewporter,
      fractions,
      alphas,
      shapes,
      seat,
      pointer: None,
      keyboard: None,
      cursor: None,
      keys: None,
      kit: Kit::new()?,
      pins: Vec::new(),
      menu: None,
      next_id: 0,
      hover: None,
      focus: None,
      press: None,
      last_click: None,
      scrolled: 0.0,
    };
    shell
      .queue
      .roundtrip(&mut shell.state)
      .context("Cannot read the seat")?;
    shell.sync_seat();
    Ok(shell)
  }

  /// Serves requests and events until the connection is lost, then takes every pin down.
  fn run(&mut self, requests: &mpsc::Receiver<Request>, wake: &OwnedFd) {
    loop {
      for request in requests.try_iter() {
        match request {
          Request::Open { app, image } => self.open(app, image),
        }
      }
      self.sync_seat();
      self.handle_events();
      self.tick_labels();
      if let Err(error) = self.paint_menu() {
        tracing::error!(%error, "Cannot paint the pin menu");
      }
      let timeout = self
        .pins
        .iter()
        .any(|pin| pin.label.since.is_some())
        .then_some(LABEL_TICK);
      if let Err(error) = self.wait(timeout, wake) {
        tracing::error!(%error, "Pins lost their Wayland connection");
        break;
      }
    }
    self.close_menu();
    for pin in self.pins.drain(..) {
      pin.destroy();
    }
    let _ = self.connection.flush();
  }

  /// Reads what arrives, waking for the pipe or after `timeout`.
  fn wait(&mut self, timeout: Option<Duration>, wake: &OwnedFd) -> Result<()> {
    self.queue.flush()?;
    if let Some(guard) = self.queue.prepare_read() {
      let fd = guard.connection_fd();
      let mut fds = [
        rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN),
        rustix::event::PollFd::new(wake, rustix::event::PollFlags::IN),
      ];
      let timeout = timeout.map(|timeout| rustix::event::Timespec {
        tv_sec: timeout.as_secs() as i64,
        tv_nsec: i64::from(timeout.subsec_nanos()),
      });
      match rustix::event::poll(&mut fds, timeout.as_ref()) {
        Ok(_) if fds[0].revents().contains(rustix::event::PollFlags::IN) => {
          guard.read()?;
        },
        Ok(_) | Err(rustix::io::Errno::INTR) => drop(guard),
        Err(error) => return Err(error.into()),
      }
      let mut drained = [0u8; 64];
      while matches!(rustix::io::read(wake, &mut drained), Ok(count) if count > 0) {}
    }
    self.queue.dispatch_pending(&mut self.state)?;
    Ok(())
  }

  /// Takes the seat's pointer and keyboard when it has them, and lets them go when they leave.
  fn sync_seat(&mut self) {
    let Some(seat) = &self.seat else {
      return;
    };
    if self.state.seat_pointer != self.pointer.is_some() {
      if self.state.seat_pointer {
        let pointer = seat.get_pointer(&self.handle, ());
        self.state.pointer_version = pointer.version();
        self.cursor = self
          .shapes
          .as_ref()
          .map(|shapes| shapes.get_pointer(&pointer, &self.handle, ()));
        self.pointer = Some(pointer);
      } else {
        if let Some(cursor) = self.cursor.take() {
          cursor.destroy();
        }
        if let Some(pointer) = self.pointer.take()
          && pointer.version() >= 3
        {
          pointer.release();
        }
        self.hover = None;
        self.press = None;
      }
    }
    if self.state.seat_keyboard != self.keyboard.is_some() {
      if self.state.seat_keyboard {
        self.keyboard = Some(seat.get_keyboard(&self.handle, ()));
      } else {
        if let Some(keyboard) = self.keyboard.take()
          && keyboard.version() >= 3
        {
          keyboard.release();
        }
        self.keys = None;
        self.focus = None;
      }
    }
  }

  fn open(&mut self, app: AppHandle, image: PinImage) {
    if self.pins.len() >= MAX_PINS {
      tracing::warn!("Pin limit reached");
      report(&app, "notification_error_pin_limit");
      return;
    }
    let id = self.next_id;
    self.next_id += 1;
    let lang = crate::i18n::get_lang(&app);
    let handle = &self.handle;
    let surface = self
      .compositor
      .create_surface(handle, Some(Target::Pin(id)));
    let xdg = self.wm.get_xdg_surface(&surface, handle, Target::Pin(id));
    let toplevel = xdg.get_toplevel(handle, id);
    toplevel.set_title(crate::i18n::tray(&lang).pin.into());
    toplevel.set_app_id(crate::app::desktop_entry::APP_ID.into());
    let viewport = self
      .viewporter
      .as_ref()
      .map(|viewporter| viewporter.get_viewport(&surface, handle, ()));
    let fraction = self
      .fractions
      .as_ref()
      .map(|fractions| fractions.get_fractional_scale(&surface, handle, Target::Pin(id)));
    let alpha = self
      .alphas
      .as_ref()
      .map(|alphas| alphas.get_surface(&surface, handle, ()));
    let label_surface = self.compositor.create_surface(handle, None);
    let subsurface = self
      .subcompositor
      .get_subsurface(&label_surface, &surface, handle, ());
    // Its fade repaints on its own, without the pin.
    subsurface.set_desync();
    // The label never takes the pointer from the pin under it.
    let nothing = self.compositor.create_region(handle, ());
    label_surface.set_input_region(Some(&nothing));
    nothing.destroy();
    let label_viewport = self
      .viewporter
      .as_ref()
      .map(|viewporter| viewporter.get_viewport(&label_surface, handle, ()));
    let zoom = steps::opening_zoom(image.width, image.height, 0);
    surface.commit();
    self.pins.push(Pin {
      id,
      app,
      lang,
      image,
      surface,
      xdg,
      toplevel,
      viewport,
      fraction,
      alpha,
      label: Label {
        surface: label_surface,
        subsurface,
        viewport: label_viewport,
        frames: Frames::default(),
        text: String::new(),
        since: None,
        shown: false,
      },
      frames: Frames::default(),
      scale: 1.0,
      zoom,
      opacity: OPACITIES.len() - 1,
      configured: false,
      painted: None,
      geometry: (0, 0, 1, 1),
    });
  }

  fn pin_mut(&mut self, id: u64) -> Option<&mut Pin> {
    self.pins.iter_mut().find(|pin| pin.id == id)
  }

  fn target_of(&self, surface: &ObjectId) -> Option<Target> {
    if self
      .menu
      .as_ref()
      .is_some_and(|menu| menu.surface.id() == *surface)
    {
      return Some(Target::Menu);
    }
    self
      .pins
      .iter()
      .find(|pin| pin.surface.id() == *surface)
      .map(|pin| Target::Pin(pin.id))
  }

  fn handle_events(&mut self) {
    for event in std::mem::take(&mut self.state.events) {
      match event {
        Event::Configure { target, serial } => self.configured(target, serial),
        Event::Close(id) => self.close(id),
        Event::PopupDone => {
          tracing::debug!("The desktop closed the pin menu");
          self.close_menu();
        },
        Event::Scale {
          target,
          scale,
          fractional,
        } => self.rescale(target, scale, fractional),
        Event::PointerEnter {
          surface,
          serial,
          at,
        } => {
          let target = self.target_of(&surface);
          self.hover = target.map(|target| (target, at));
          if let Some(cursor) = &self.cursor {
            let shape = match target {
              Some(Target::Pin(_)) => wp_cursor_shape_device_v1::Shape::Move,
              _ => wp_cursor_shape_device_v1::Shape::Default,
            };
            cursor.set_shape(serial, shape);
          }
          self.hover_menu();
        },
        Event::PointerLeave => {
          self.hover = None;
          self.press = None;
          if let Some(menu) = &mut self.menu
            && menu.hovered.take().is_some()
          {
            menu.dirty = true;
          }
        },
        Event::PointerMotion { at } => {
          if let Some((_, place)) = &mut self.hover {
            *place = at;
          }
          if let Some(menu) = &mut self.menu
            && matches!(self.hover, Some((Target::Menu, _)))
          {
            menu.armed = true;
          }
          self.hover_menu();
          self.follow_drag(at);
        },
        Event::Button {
          serial,
          button,
          pressed,
        } => self.button(serial, button, pressed),
        Event::Wheel {
          discrete,
          continuous,
        } => self.wheel(discrete, continuous),
        Event::Keymap { fd, size } => match Keys::new(fd, size) {
          Ok(keys) => self.keys = Some(keys),
          Err(error) => {
            tracing::warn!(%error, "Pins cannot read the keyboard layout");
            self.keys = None;
          },
        },
        Event::KeyboardEnter { surface } => self.focus = self.target_of(&surface),
        Event::KeyboardLeave => self.focus = None,
        Event::Key { serial, key } => self.key(serial, key),
        Event::Modifiers {
          depressed,
          latched,
          locked,
          group,
        } => {
          if let Some(keys) = &mut self.keys {
            keys.modifiers(depressed, latched, locked, group);
          }
        },
      }
    }
  }

  fn configured(&mut self, target: Target, serial: u32) {
    match target {
      Target::Pin(id) => {
        let Some(pin) = self.pins.iter_mut().find(|pin| pin.id == id) else {
          return;
        };
        pin.xdg.ack_configure(serial);
        pin.configured = true;
        if let Err(error) = paint_pin(pin, &self.compositor, &self.shm, &self.handle) {
          tracing::error!(%error, "Cannot paint a pin");
        }
        pin.surface.commit();
      },
      Target::Menu => {
        if let Some(menu) = &mut self.menu {
          menu.xdg.ack_configure(serial);
          menu.configured = true;
          menu.dirty = true;
        }
      },
    }
  }

  fn rescale(&mut self, target: Target, scale: f64, fractional: bool) {
    if !(scale.is_finite() && scale > 0.0) {
      return;
    }
    match target {
      Target::Pin(id) => {
        let shm = self.shm.clone();
        let handle = self.handle.clone();
        let compositor = self.compositor.clone();
        let Some(pin) = self.pin_mut(id) else {
          return;
        };
        // Compositors send both scales, in either order; a fractional one wins over the
        // rounded-up integer one, or a 150% pin would draw at 200% and show shrunk.
        if pin.fraction.is_some() && !fractional {
          return;
        }
        if pin.scale == scale {
          return;
        }
        pin.scale = scale;
        if pin.configured {
          if let Err(error) = paint_pin(pin, &compositor, &shm, &handle) {
            tracing::error!(%error, "Cannot paint a pin");
          }
          pin.surface.commit();
        }
      },
      Target::Menu => {
        // The menu opens at its pin's scale; with fractional scales, the integer one would
        // only blur it.
        if self.fractions.is_some() && !fractional {
          return;
        }
        if let Some(menu) = &mut self.menu {
          menu.scale = scale;
          menu.dirty = true;
        }
      },
    }
  }

  fn hover_menu(&mut self) {
    let Some(menu) = &mut self.menu else {
      return;
    };
    let hovered = match self.hover {
      Some((Target::Menu, at)) => menu.layout.row_at(at),
      _ => None,
    };
    if hovered != menu.hovered {
      menu.hovered = hovered;
      menu.dirty = true;
    }
  }

  /// Hands the pin to the desktop to move once a left press travels far enough.
  fn follow_drag(&mut self, at: (f64, f64)) {
    let Some(press) = &self.press else {
      return;
    };
    let (pin_id, serial) = (press.pin, press.serial);
    if (at.0 - press.at.0).abs() <= DRAG_THRESHOLD && (at.1 - press.at.1).abs() <= DRAG_THRESHOLD {
      return;
    }
    let (Some(seat), Some(pin)) = (&self.seat, self.pins.iter().find(|pin| pin.id == pin_id))
    else {
      return;
    };
    pin.toplevel._move(seat, serial);
    self.press = None;
    self.last_click = None;
  }

  fn button(&mut self, serial: u32, button: u32, pressed: bool) {
    let Some((target, at)) = self.hover else {
      return;
    };
    match target {
      Target::Menu => {
        let chosen = {
          let Some(menu) = &mut self.menu else {
            return;
          };
          if pressed {
            menu.armed = true;
            return;
          }
          if !menu.armed {
            return;
          }
          let command = menu
            .layout
            .row_at(at)
            .and_then(|row| menu.layout.command(row));
          command.map(|command| (menu.pin, command))
        };
        if let Some((pin, command)) = chosen {
          self.close_menu();
          self.command(pin, command);
        }
      },
      Target::Pin(id) => {
        if !pressed {
          if button == BUTTON_LEFT {
            self.press = None;
          }
          return;
        }
        match button {
          BUTTON_LEFT => {
            let now = Instant::now();
            let double = self.last_click.is_some_and(|(pin, when, place)| {
              pin == id
                && now.saturating_duration_since(when) <= DOUBLE_CLICK
                && (place.0 - at.0).abs() <= DOUBLE_CLICK_DISTANCE
                && (place.1 - at.1).abs() <= DOUBLE_CLICK_DISTANCE
            });
            if double {
              self.last_click = None;
              self.press = None;
              self.close(id);
            } else {
              self.last_click = Some((id, now, at));
              self.press = Some(Press {
                pin: id,
                serial,
                at,
              });
            }
          },
          BUTTON_RIGHT => {
            self.press = None;
            self.open_menu(id, at, serial);
          },
          _ => {},
        }
      },
    }
  }

  fn wheel(&mut self, discrete: Option<f64>, continuous: f64) {
    let Some((Target::Pin(id), _)) = self.hover else {
      return;
    };
    // Whole notches when the wheel reports them; touchpads add up to notches.
    let notches = match discrete {
      Some(value120) => {
        self.scrolled = 0.0;
        value120 / NOTCH_120
      },
      None => {
        self.scrolled += continuous / NOTCH_CONTINUOUS;
        let whole = self.scrolled.trunc();
        self.scrolled -= whole;
        whole
      },
    };
    // Scrolling down is positive on Wayland; up zooms in, as on Windows.
    let notches = -(notches.round() as i32);
    if notches == 0 {
      return;
    }
    let ctrl = self.focus == Some(Target::Pin(id))
      && self
        .keys
        .as_ref()
        .is_some_and(|keys| keys.active(xkbcommon_dl::XKB_MOD_NAME_CTRL));
    let Some((zoom, opacity, size)) = self
      .pins
      .iter()
      .find(|pin| pin.id == id)
      .map(|pin| (pin.zoom, pin.opacity, (pin.image.width, pin.image.height)))
    else {
      return;
    };
    if ctrl {
      let next = steps::opacity_after(opacity, notches);
      if next != opacity {
        self.set_opacity(id, next);
      }
    } else {
      let next = steps::zoom_after(zoom, notches, size.0, size.1, 0);
      if next != zoom {
        self.set_zoom(id, next);
      }
    }
  }

  fn key(&mut self, serial: u32, key: u32) {
    let Some(keys) = &self.keys else {
      return;
    };
    let sym = keys.sym(key);
    let ctrl = keys.active(xkbcommon_dl::XKB_MOD_NAME_CTRL);
    let shift = keys.active(xkbcommon_dl::XKB_MOD_NAME_SHIFT);
    if let Some(menu) = &mut self.menu {
      let chosen = match sym {
        key::ESCAPE => {
          self.close_menu();
          return;
        },
        key::UP | key::DOWN => {
          let direction = if sym == key::UP { -1 } else { 1 };
          menu.hovered = menu.layout.step(menu.hovered, direction);
          menu.armed = true;
          menu.dirty = true;
          None
        },
        key::RETURN | key::KP_ENTER | key::SPACE => menu
          .hovered
          .and_then(|row| menu.layout.command(row))
          .map(|command| (menu.pin, command)),
        _ => None,
      };
      if let Some((pin, command)) = chosen {
        self.close_menu();
        self.command(pin, command);
      }
      return;
    }
    let Some(Target::Pin(id)) = self.focus else {
      return;
    };
    match sym {
      key::ESCAPE => self.close(id),
      key::LOWER_C | key::UPPER_C if ctrl => self.command(id, Command::Copy),
      key::MENU => self.open_menu_at_corner(id, serial),
      key::F10 if shift => self.open_menu_at_corner(id, serial),
      _ => {},
    }
  }

  /// A keyboard-opened menu appears at the image's corner, as on Windows.
  fn open_menu_at_corner(&mut self, id: u64, serial: u32) {
    let Some(pin) = self.pins.iter().find(|pin| pin.id == id) else {
      return;
    };
    let corner = (f64::from(pin.geometry.0), f64::from(pin.geometry.1));
    self.open_menu(id, corner, serial);
  }

  /// Opens the menu as a popup at `at` (the pin surface's logical pixels); the desktop flips or
  /// slides it to keep it on screen, and closes it on a click elsewhere.
  fn open_menu(&mut self, id: u64, at: (f64, f64), serial: u32) {
    self.close_menu();
    let Some(seat) = self.seat.clone() else {
      return;
    };
    let Some(pin) = self.pins.iter().find(|pin| pin.id == id) else {
      return;
    };
    let scale = pin.scale;
    let layout = match menu::layout(&pin.lang, &mut self.kit) {
      Ok(layout) => layout,
      Err(error) => {
        tracing::error!(%error, "Cannot lay out the pin menu");
        return;
      },
    };
    use xdg_positioner::{Anchor, ConstraintAdjustment, Gravity};
    let handle = &self.handle;
    let positioner = self.wm.create_positioner(handle, ());
    positioner.set_size(layout.width, layout.height);
    // Relative to the window geometry: the image, not its shadow.
    let x = (at.0.floor() as i32 - pin.geometry.0).clamp(0, pin.geometry.2 - 1);
    let y = (at.1.floor() as i32 - pin.geometry.1).clamp(0, pin.geometry.3 - 1);
    positioner.set_anchor_rect(x, y, 1, 1);
    positioner.set_anchor(Anchor::TopLeft);
    positioner.set_gravity(Gravity::BottomRight);
    positioner.set_constraint_adjustment(
      ConstraintAdjustment::FlipX
        | ConstraintAdjustment::FlipY
        | ConstraintAdjustment::SlideX
        | ConstraintAdjustment::SlideY,
    );
    let surface = self.compositor.create_surface(handle, Some(Target::Menu));
    let xdg = self.wm.get_xdg_surface(&surface, handle, Target::Menu);
    let popup = xdg.get_popup(Some(&pin.xdg), &positioner, handle, ());
    positioner.destroy();
    let viewport = self
      .viewporter
      .as_ref()
      .map(|viewporter| viewporter.get_viewport(&surface, handle, ()));
    popup.grab(&seat, serial);
    surface.commit();
    self.menu = Some(Menu {
      pin: id,
      surface,
      xdg,
      popup,
      viewport,
      frames: Frames::default(),
      layout,
      scale,
      hovered: None,
      armed: false,
      configured: false,
      dirty: true,
    });
  }

  fn close_menu(&mut self) {
    if let Some(menu) = self.menu.take() {
      // The keyboard goes back to the pin the popup grabbed it from; the desktop need not say so.
      if self.focus == Some(Target::Menu) {
        self.focus = Some(Target::Pin(menu.pin));
      }
      menu.destroy();
    }
    if matches!(self.hover, Some((Target::Menu, _))) {
      self.hover = None;
    }
  }

  fn paint_menu(&mut self) -> Result<()> {
    let Some(menu) = &mut self.menu else {
      return Ok(());
    };
    if !menu.configured || !menu.dirty {
      return Ok(());
    }
    let pixels = (
      (f64::from(menu.layout.width) * menu.scale).round() as i32,
      (f64::from(menu.layout.height) * menu.scale).round() as i32,
    );
    let (logical, size) = if menu.viewport.is_some() {
      fit(pixels, menu.scale)
    } else {
      let scale = menu.scale.round().max(1.0) as i32;
      (
        (menu.layout.width, menu.layout.height),
        (menu.layout.width * scale, menu.layout.height * scale),
      )
    };
    let paint_scale = size.0 as f32 / logical.0 as f32;
    let Some(frame) = menu.frames.next(&self.shm, &self.handle, size)? else {
      return Ok(());
    };
    {
      let mut surface = skia_safe::surfaces::wrap_pixels(
        &skia_canvas::image_info(size.0, size.1),
        &mut frame.memory,
        size.0 as usize * 4,
        None,
      )
      .ok_or_else(|| anyhow!("Cannot draw into the menu buffer"))?;
      let painter = surface.canvas();
      painter.clear(skia_safe::Color::TRANSPARENT);
      painter.scale((paint_scale, paint_scale));
      menu.layout.paint(
        &mut SkiaCanvas {
          canvas: painter,
          kit: &mut self.kit,
        },
        menu.hovered,
      )?;
    }
    present(&menu.surface, frame);
    set_scale(&menu.surface, menu.viewport.as_ref(), menu.scale, logical);
    menu.surface.commit();
    menu.dirty = false;
    Ok(())
  }

  /// Runs a menu command or shortcut. Copy and Save report their own failures.
  fn command(&mut self, id: u64, command: Command) {
    tracing::debug!(id, ?command, "Pin command");
    match command {
      Command::Copy | Command::Save => {
        let Some(pin) = self.pins.iter().find(|pin| pin.id == id) else {
          return;
        };
        drop(if command == Command::Copy {
          actions::copy(&pin.app, &pin.image)
        } else {
          actions::save(&pin.app, &pin.image)
        });
      },
      Command::OriginalSize => {
        let Some(pin) = self.pins.iter().find(|pin| pin.id == id) else {
          return;
        };
        // 1:1, or the largest step below it that fits for an enormous image.
        let zoom = steps::opening_zoom(pin.image.width, pin.image.height, 0);
        let opaque = OPACITIES.len() - 1;
        let faded = pin.opacity != opaque;
        self.set_zoom(id, zoom);
        if faded {
          self.set_opacity(id, opaque);
        }
      },
      Command::Close => self.close(id),
      Command::CloseAll => {
        self.close_menu();
        for pin in self.pins.drain(..) {
          pin.destroy();
        }
        self.hover = None;
        self.focus = None;
        self.press = None;
      },
    }
  }

  fn set_zoom(&mut self, id: u64, zoom: usize) {
    let (compositor, shm, handle) = (
      self.compositor.clone(),
      self.shm.clone(),
      self.handle.clone(),
    );
    let Some(pin) = self.pin_mut(id) else {
      return;
    };
    pin.zoom = zoom;
    if pin.configured {
      if let Err(error) = paint_pin(pin, &compositor, &shm, &handle) {
        tracing::error!(%error, "Cannot paint a pin");
      }
      pin.surface.commit();
    }
    show_label(pin, (ZOOMS[zoom] * 100.0).round() as u32);
  }

  fn set_opacity(&mut self, id: u64, opacity: usize) {
    let (compositor, shm, handle) = (
      self.compositor.clone(),
      self.shm.clone(),
      self.handle.clone(),
    );
    let Some(pin) = self.pin_mut(id) else {
      return;
    };
    pin.opacity = opacity;
    if pin.configured {
      if let Err(error) = paint_pin(pin, &compositor, &shm, &handle) {
        tracing::error!(%error, "Cannot paint a pin");
      }
      pin.surface.commit();
    }
    show_label(pin, u32::from(OPACITIES[opacity]));
  }

  fn tick_labels(&mut self) {
    for pin in &mut self.pins {
      if !pin.configured {
        continue;
      }
      let alpha = pin
        .label
        .since
        .and_then(|since| steps::label_alpha(since.elapsed()));
      if let Err(error) = paint_label(pin, alpha, &self.shm, &self.handle, &mut self.kit) {
        tracing::error!(%error, "Cannot paint a pin's label");
        pin.label.since = None;
      }
      if alpha.is_none() {
        pin.label.since = None;
      }
    }
  }

  fn close(&mut self, id: u64) {
    if self.menu.as_ref().is_some_and(|menu| menu.pin == id) {
      self.close_menu();
    }
    if let Some(index) = self.pins.iter().position(|pin| pin.id == id) {
      self.pins.remove(index).destroy();
    }
    if matches!(self.hover, Some((Target::Pin(pin), _)) if pin == id) {
      self.hover = None;
    }
    if self.focus == Some(Target::Pin(id)) {
      self.focus = None;
    }
    if self.press.as_ref().is_some_and(|press| press.pin == id) {
      self.press = None;
    }
  }
}

fn show_label(pin: &mut Pin, percent: u32) {
  match crate::i18n::native_settings(&pin.lang, "pin_percent") {
    Ok(text) => {
      pin.label.text = text.replace("{value}", &percent.to_string());
      pin.label.since = Some(Instant::now());
    },
    Err(error) => tracing::error!(%error, "Cannot word the pin label"),
  }
}

/// Paints the pin for its zoom, scale and opacity when they changed, and places its window
/// geometry, input and label. The caller commits.
fn paint_pin(
  pin: &mut Pin,
  compositor: &wl_compositor::WlCompositor,
  shm: &wl_shm::WlShm,
  handle: &QueueHandle<State>,
) -> Result<()> {
  let scale = pin.scale;
  let fading = pin.alpha.is_none();
  let look = (
    pin.zoom,
    scale.to_bits(),
    if fading { pin.opacity } else { 0 },
  );
  if let Some(alpha) = &pin.alpha {
    alpha.set_multiplier((f64::from(pin.alpha_value()) * f64::from(u32::MAX)).round() as u32);
  }
  if pin.painted == Some(look) {
    return Ok(());
  }
  let integer = pin.viewport.is_none();
  let scale = if integer {
    scale.round().max(1.0)
  } else {
    scale
  };
  let (width, height) = steps::scaled_size(pin.image.width, pin.image.height, ZOOMS[pin.zoom]);
  let margin = pixels::margin((96.0 * scale).round() as u32);
  let content = (width as i32 + 2 * margin, height as i32 + 2 * margin);
  let (logical, size) = fit(content, scale);
  let image: Cow<'_, [u8]> = if (width, height) == (pin.image.width, pin.image.height) {
    Cow::Borrowed(pin.image.rgba.as_slice())
  } else {
    Cow::Owned(pixels::scale(
      &pin.image.rgba,
      pin.image.width,
      pin.image.height,
      width,
      height,
    ))
  };
  let mut composed = vec![0u8; content.0 as usize * content.1 as usize * 4];
  pixels::compose(&mut composed, &image, width, height, margin);
  drop(image);
  let alpha = pin.alpha_value();
  let Some(frame) = pin.frames.next(shm, handle, size)? else {
    // Both buffers still show: the next change paints.
    return Ok(());
  };
  frame.memory.fill(0);
  let row = content.0 as usize * 4;
  let stride = size.0 as usize * 4;
  for (index, source) in composed.chunks_exact(row).enumerate() {
    let target = &mut frame.memory[index * stride..index * stride + row];
    target.copy_from_slice(source);
    if fading && alpha < 1.0 {
      // Premultiplied pixels fade by scaling every channel.
      for channel in target.iter_mut() {
        *channel = (f32::from(*channel) * alpha).round() as u8;
      }
    }
  }
  present(&pin.surface, frame);
  set_scale(&pin.surface, pin.viewport.as_ref(), scale, logical);
  // The image is the window: placement, snapping and clicks ignore the shadow around it.
  let to_logical = |value: i32| (f64::from(value) / scale).round() as i32;
  let geometry = (
    to_logical(margin),
    to_logical(margin),
    to_logical(width as i32).max(1),
    to_logical(height as i32).max(1),
  );
  pin
    .xdg
    .set_window_geometry(geometry.0, geometry.1, geometry.2, geometry.3);
  pin.toplevel.set_min_size(geometry.2, geometry.3);
  pin.toplevel.set_max_size(geometry.2, geometry.3);
  let input = compositor.create_region(handle, ());
  input.add(geometry.0, geometry.1, geometry.2, geometry.3);
  pin.surface.set_input_region(Some(&input));
  input.destroy();
  pin.geometry = geometry;
  pin
    .label
    .subsurface
    .set_position(geometry.0 + LABEL_INSET, geometry.1 + LABEL_INSET);
  pin.painted = Some(look);
  Ok(())
}

/// Paints the label at `alpha` (times the pin's opacity), or takes it down for `None`.
fn paint_label(
  pin: &mut Pin,
  alpha: Option<f32>,
  shm: &wl_shm::WlShm,
  handle: &QueueHandle<State>,
  kit: &mut Kit,
) -> Result<()> {
  let opacity = pin.alpha_value();
  let label = &mut pin.label;
  let Some(alpha) = alpha else {
    if label.shown {
      label.surface.attach(None, 0, 0);
      label.surface.commit();
      label.shown = false;
    }
    return Ok(());
  };
  let style = TextStyle::DIMENSIONS;
  let width = (kit.measure_text(&label.text, style)?.ceil() as i32 + 2 * LABEL_PADDING)
    .min(pin.geometry.2 - 2 * LABEL_INSET)
    .max(1);
  let logical_size = (width, LABEL_HEIGHT);
  let integer = label.viewport.is_none();
  let scale = if integer {
    pin.scale.round().max(1.0)
  } else {
    pin.scale
  };
  let size = (
    (f64::from(width) * scale).round() as i32,
    (f64::from(LABEL_HEIGHT) * scale).round() as i32,
  );
  let Some(frame) = label.frames.next(shm, handle, size)? else {
    return Ok(());
  };
  {
    let mut surface = skia_safe::surfaces::wrap_pixels(
      &skia_canvas::image_info(size.0, size.1),
      &mut frame.memory,
      size.0 as usize * 4,
      None,
    )
    .ok_or_else(|| anyhow!("Cannot draw into the label buffer"))?;
    let painter = surface.canvas();
    painter.clear(skia_safe::Color::TRANSPARENT);
    painter.scale((
      size.0 as f32 / width as f32,
      size.1 as f32 / LABEL_HEIGHT as f32,
    ));
    let opacity = (alpha * opacity * 255.0).round() as u32;
    painter.save_layer_alpha(None, opacity);
    let mut canvas = SkiaCanvas {
      canvas: painter,
      kit,
    };
    canvas.panel(RECT {
      left: 0,
      top: 0,
      right: width,
      bottom: LABEL_HEIGHT,
    })?;
    canvas.text(
      RECT {
        left: LABEL_PADDING,
        top: 7,
        right: width - LABEL_PADDING,
        bottom: LABEL_HEIGHT - 7,
      },
      &label.text,
      style,
      palette::TEXT,
    )?;
    painter.restore();
  }
  present(&label.surface, frame);
  set_scale(&label.surface, label.viewport.as_ref(), scale, logical_size);
  label.surface.commit();
  label.shown = true;
  Ok(())
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
  fn event(
    _: &mut Self,
    _: &wl_registry::WlRegistry,
    _: wl_registry::Event,
    _: &GlobalListContents,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

impl Dispatch<XdgWmBase, ()> for State {
  fn event(
    _: &mut Self,
    wm: &XdgWmBase,
    event: xdg_wm_base::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let xdg_wm_base::Event::Ping { serial } = event {
      wm.pong(serial);
    }
  }
}

impl Dispatch<XdgSurface, Target> for State {
  fn event(
    state: &mut Self,
    _: &XdgSurface,
    event: xdg_surface::Event,
    target: &Target,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let xdg_surface::Event::Configure { serial } = event {
      state.events.push(Event::Configure {
        target: *target,
        serial,
      });
    }
  }
}

impl Dispatch<XdgToplevel, u64> for State {
  fn event(
    state: &mut Self,
    _: &XdgToplevel,
    event: xdg_toplevel::Event,
    id: &u64,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let xdg_toplevel::Event::Close = event {
      state.events.push(Event::Close(*id));
    }
  }
}

impl Dispatch<XdgPopup, ()> for State {
  fn event(
    state: &mut Self,
    _: &XdgPopup,
    event: xdg_popup::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let xdg_popup::Event::PopupDone = event {
      state.events.push(Event::PopupDone);
    }
  }
}

impl Dispatch<WpFractionalScaleV1, Target> for State {
  fn event(
    state: &mut Self,
    _: &WpFractionalScaleV1,
    event: wp_fractional_scale_v1::Event,
    target: &Target,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
      state.events.push(Event::Scale {
        target: *target,
        scale: f64::from(scale) / 120.0,
        fractional: true,
      });
    }
  }
}

impl Dispatch<wl_surface::WlSurface, Option<Target>> for State {
  fn event(
    state: &mut Self,
    _: &wl_surface::WlSurface,
    event: wl_surface::Event,
    target: &Option<Target>,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    // Without fractional scales, the compositor's integer scale for the surface.
    if let (wl_surface::Event::PreferredBufferScale { factor }, Some(target)) = (event, target) {
      state.events.push(Event::Scale {
        target: *target,
        scale: f64::from(factor.max(1)),
        fractional: false,
      });
    }
  }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for State {
  fn event(
    _: &mut Self,
    _: &wl_buffer::WlBuffer,
    event: wl_buffer::Event,
    busy: &Arc<AtomicBool>,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let wl_buffer::Event::Release = event {
      busy.store(false, Ordering::Release);
    }
  }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
  fn event(
    state: &mut Self,
    _: &wl_seat::WlSeat,
    event: wl_seat::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let wl_seat::Event::Capabilities {
      capabilities: WEnum::Value(capabilities),
    } = event
    {
      state.seat_pointer = capabilities.contains(wl_seat::Capability::Pointer);
      state.seat_keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
    }
  }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
  fn event(
    state: &mut Self,
    _: &wl_pointer::WlPointer,
    event: wl_pointer::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    let vertical = |axis: &WEnum<wl_pointer::Axis>| {
      matches!(axis, WEnum::Value(wl_pointer::Axis::VerticalScroll))
    };
    match event {
      wl_pointer::Event::Enter {
        serial,
        surface,
        surface_x,
        surface_y,
      } => state.events.push(Event::PointerEnter {
        surface: surface.id(),
        serial,
        at: (surface_x, surface_y),
      }),
      wl_pointer::Event::Leave { .. } => state.events.push(Event::PointerLeave),
      wl_pointer::Event::Motion {
        surface_x,
        surface_y,
        ..
      } => state.events.push(Event::PointerMotion {
        at: (surface_x, surface_y),
      }),
      wl_pointer::Event::Button {
        serial,
        button,
        state: pressed,
        ..
      } => state.events.push(Event::Button {
        serial,
        button,
        pressed: matches!(pressed, WEnum::Value(wl_pointer::ButtonState::Pressed)),
      }),
      wl_pointer::Event::Axis { axis, value, .. } if vertical(&axis) => {
        state.wheel_continuous += value;
        // Before version 5 no frame groups the events.
        if state.pointer_version < 5 {
          flush_wheel(state);
        }
      },
      wl_pointer::Event::AxisValue120 { axis, value120 } if vertical(&axis) => {
        *state.wheel_discrete.get_or_insert(0.0) += f64::from(value120);
      },
      wl_pointer::Event::AxisDiscrete { axis, discrete } if vertical(&axis) => {
        // Superseded by value120 from version 8, which sends that instead.
        *state.wheel_discrete.get_or_insert(0.0) += f64::from(discrete) * NOTCH_120;
      },
      wl_pointer::Event::Frame => flush_wheel(state),
      _ => {},
    }
  }
}

/// Hands on one frame's scrolling, if any.
fn flush_wheel(state: &mut State) {
  let discrete = state.wheel_discrete.take();
  let continuous = std::mem::take(&mut state.wheel_continuous);
  if discrete.is_some() || continuous != 0.0 {
    state.events.push(Event::Wheel {
      discrete,
      continuous,
    });
  }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
  fn event(
    state: &mut Self,
    _: &wl_keyboard::WlKeyboard,
    event: wl_keyboard::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    match event {
      wl_keyboard::Event::Keymap {
        format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
        fd,
        size,
      } => state.events.push(Event::Keymap { fd, size }),
      wl_keyboard::Event::Enter { surface, .. } => state.events.push(Event::KeyboardEnter {
        surface: surface.id(),
      }),
      wl_keyboard::Event::Leave { .. } => state.events.push(Event::KeyboardLeave),
      wl_keyboard::Event::Key {
        serial,
        key,
        state: WEnum::Value(wl_keyboard::KeyState::Pressed),
        ..
      } => state.events.push(Event::Key { serial, key }),
      wl_keyboard::Event::Modifiers {
        mods_depressed,
        mods_latched,
        mods_locked,
        group,
        ..
      } => state.events.push(Event::Modifiers {
        depressed: mods_depressed,
        latched: mods_latched,
        locked: mods_locked,
        group,
      }),
      _ => {},
    }
  }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: wl_subcompositor::WlSubcompositor);
delegate_noop!(State: wl_subsurface::WlSubsurface);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: wl_region::WlRegion);
delegate_noop!(State: XdgPositioner);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WpFractionalScaleManagerV1);
delegate_noop!(State: WpAlphaModifierV1);
delegate_noop!(State: WpAlphaModifierSurfaceV1);
delegate_noop!(State: WpCursorShapeManagerV1);
delegate_noop!(State: WpCursorShapeDeviceV1);

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_surface_covers_its_pixels_one_to_one_at_any_scale() {
    assert_eq!(fit((591, 391), 1.0), ((591, 391), (591, 391)));
    // At 200% an odd size gets a transparent pixel more, never a stretched image.
    assert_eq!(fit((591, 391), 2.0), ((296, 196), (592, 392)));
    // At 125% the buffer is the surface's physical size, at least the content's.
    let ((width, height), (buffer_width, buffer_height)) = fit((591, 391), 1.25);
    assert_eq!((width, height), (473, 313));
    assert_eq!((buffer_width, buffer_height), (591, 391));
    assert_eq!(fit((0, 0), 1.5).0, (1, 1));
  }
}
