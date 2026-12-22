//! The tray icon on X11 desktops whose panel has no StatusNotifierItem host (Trinity, LXDE,
//! IceWM, tint2 and other XEmbed-only notification areas). The icon docks into the panel through
//! the freedesktop System Tray protocol, and since such a tray has no D-Bus menu to show, its
//! right-click menu is Flinch's own popup (`menu`).
//!
//! Desktops with a host (KDE, GNOME's extension, XFCE, Cinnamon, MATE) keep the StatusNotifierItem
//! that `tray-icon` publishes; this module only takes over where nobody would show it.

mod menu;

use std::os::fd::AsFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
  Atom, AtomEnum, BackPixmap, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
  CreateGCAux, CreateWindowAux, EventMask, Gcontext, ImageFormat, ImageOrder, Keycode, PropMode,
  Screen, VisualClass, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::context::{AppHandle, Image, WeakAppHandle};

/// The D-Bus name of the service that lists StatusNotifierItems for the panel to show.
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// System Tray protocol: the opcode asking the tray to embed a window.
const REQUEST_DOCK: u32 = 0;
/// XEmbed: the embedder maps the window.
const XEMBED_MAPPED: u32 = 1;
/// The icon's size until the tray gives it one.
const START_SIZE: u16 = 22;
/// How often the thread looks for a new icon or a stop between X events.
const TICK: Duration = Duration::from_millis(100);
/// How long the session bus has to say whether a host is there.
const BUS_TIMEOUT: Duration = Duration::from_secs(3);
const KEYSYM_ESCAPE: u32 = 0xff1b;
const BUTTON_LEFT: u8 = 1;
const BUTTON_RIGHT: u8 = 3;

x11rb::atom_manager! {
  Atoms: AtomsCookie {
    _NET_SYSTEM_TRAY_OPCODE,
    MANAGER,
    _XEMBED_INFO,
    _NET_WM_NAME,
    UTF8_STRING,
  }
}

static STOP: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The artwork to show next, handed over by the tray's owner thread.
static PENDING: Mutex<Option<Artwork>> = Mutex::new(None);

/// Straight-alpha RGBA artwork.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Artwork {
  rgba: Vec<u8>,
  width: u32,
  height: u32,
}

impl Artwork {
  fn from_image(image: &Image<'_>) -> Self {
    let (rgba, width, height) = image.rgba();
    Self {
      rgba: rgba.to_vec(),
      width,
      height,
    }
  }
}

/// Called once the StatusNotifierItem exists: when no host would show it on an X11 desktop, the
/// icon docks through XEmbed instead. Without any way to show it, the log says so.
pub(super) fn start(app: &AppHandle) {
  let Some(artwork) = super::icon::load_tray_icon().map(|image| Artwork::from_image(&image)) else {
    return;
  };
  let app = app.downgrade();
  let x11 = crate::x11::session();
  super::runtime::spawn(async move {
    match host_present().await {
      Ok(true) => tracing::debug!("A StatusNotifierItem host shows the tray icon"),
      Ok(false) if x11 => spawn(app, artwork),
      Ok(false) => tracing::warn!(
        "No StatusNotifierItem host on the session bus ({WATCHER}): the desktop shows no tray \
         icon for Flinch"
      ),
      // ksni cannot publish without the bus either, so XEmbed is the only chance left.
      Err(error) if x11 => {
        tracing::warn!(%error, "Cannot ask the session bus for a tray host; docking through XEmbed");
        spawn(app, artwork);
      },
      Err(error) => tracing::warn!(%error, "Cannot ask the session bus for a tray host"),
    }
  });
}

fn spawn(app: WeakAppHandle, artwork: Artwork) {
  if RUNNING.swap(true, Ordering::AcqRel) {
    return;
  }
  STOP.store(false, Ordering::Release);
  tracing::info!("No StatusNotifierItem host: the tray icon docks in the X notification area");
  let started = std::thread::Builder::new()
    .name("tray-xembed".into())
    .spawn(move || {
      match Dock::open(app, artwork) {
        Ok(mut dock) => {
          if let Err(error) = dock.run() {
            tracing::error!(%error, "The XEmbed tray icon stopped");
          }
          dock.close();
        },
        Err(error) => tracing::error!(%error, "Cannot show the tray icon through XEmbed"),
      }
      RUNNING.store(false, Ordering::Release);
    });
  if let Err(error) = started {
    RUNNING.store(false, Ordering::Release);
    tracing::error!(%error, "Cannot start the XEmbed tray icon thread");
  }
}

/// The recording state changed the artwork; the docked icon, if any, repaints with it.
pub(super) fn set_icon(image: &Image<'_>) {
  if !RUNNING.load(Ordering::Acquire) {
    return;
  }
  match PENDING.lock() {
    Ok(mut pending) => *pending = Some(Artwork::from_image(image)),
    Err(error) => tracing::error!(%error, "XEmbed tray icon state poisoned"),
  }
}

pub(super) fn shutdown() {
  STOP.store(true, Ordering::Release);
}

/// Whether a StatusNotifierWatcher owns its name on the session bus.
async fn host_present() -> Result<bool> {
  let ask = async {
    let connection = zbus::Connection::session().await?;
    let reply = connection
      .call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(WATCHER,),
      )
      .await?;
    anyhow::Ok(reply.body().deserialize::<bool>()?)
  };
  tokio::time::timeout(BUS_TIMEOUT, ask)
    .await
    .map_err(|_| anyhow!("The session bus did not answer"))?
}

/// `host_present`, from a thread outside the runtime.
fn host_present_now() -> Result<bool> {
  let (sender, receiver) = std::sync::mpsc::channel();
  super::runtime::spawn(async move {
    // The thread stops waiting after the timeout; a late answer has nobody to tell.
    drop(sender.send(host_present().await));
  });
  receiver
    .recv_timeout(BUS_TIMEOUT + Duration::from_secs(1))
    .map_err(|_| anyhow!("The session bus did not answer"))?
}

/// Whether the screen's pixels are BGRX in memory, the only layout the icon and menu paint.
fn bgrx_screen(setup: &x11rb::protocol::xproto::Setup, screen: &Screen) -> bool {
  let visual = screen
    .allowed_depths
    .iter()
    .flat_map(|depth| &depth.visuals)
    .find(|visual| visual.visual_id == screen.root_visual);
  let format = setup
    .pixmap_formats
    .iter()
    .find(|format| format.depth == screen.root_depth);
  matches!(
    (visual, format),
    (Some(visual), Some(format))
      if visual.class == VisualClass::TRUE_COLOR
        && (visual.red_mask, visual.green_mask, visual.blue_mask) == (0xff0000, 0xff00, 0xff)
        && format.bits_per_pixel == 32
        && setup.image_byte_order == ImageOrder::LSB_FIRST
  )
}

/// Premultiplies `artwork` and scales it to a `side`-pixel square.
fn scaled(artwork: &Artwork, side: u32) -> Option<Vec<u8>> {
  let mut rgba = artwork.rgba.clone();
  for pixel in rgba.as_chunks_mut::<4>().0 {
    let alpha = u16::from(pixel[3]);
    for channel in &mut pixel[..3] {
      *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
    }
  }
  let image = image::RgbaImage::from_raw(artwork.width, artwork.height, rgba)?;
  let mut out =
    image::imageops::resize(&image, side, side, image::imageops::FilterType::CatmullRom).into_raw();
  // The filter can overshoot; a premultiplied channel never exceeds its alpha.
  for pixel in out.as_chunks_mut::<4>().0 {
    let alpha = pixel[3];
    for channel in &mut pixel[..3] {
      *channel = (*channel).min(alpha);
    }
  }
  Some(out)
}

/// Lays premultiplied RGBA `art` (a `side` square) centred over `background`, BGRX rows of
/// `width` by `height`.
fn compose(background: &mut [u8], width: usize, height: usize, art: &[u8], side: usize) {
  let left = width.saturating_sub(side) / 2;
  let top = height.saturating_sub(side) / 2;
  for y in 0..side.min(height) {
    for x in 0..side.min(width) {
      let source = (y * side + x) * 4;
      let target = ((top + y) * width + left + x) * 4;
      let (Some(pixel), Some(under)) = (
        art.get(source..source + 4),
        background.get_mut(target..target + 4),
      ) else {
        continue;
      };
      let keep = 255 - u16::from(pixel[3]);
      for (channel, value) in [(2, pixel[0]), (1, pixel[1]), (0, pixel[2])] {
        under[channel] =
          (u16::from(value) + (u16::from(under[channel]) * keep + 127) / 255).min(255) as u8;
      }
    }
  }
}

/// What a dock attempt found.
#[derive(Debug, PartialEq, Eq)]
enum Docking {
  /// No notification area yet: its MANAGER announcement docks the icon.
  Waiting,
  Docked,
  /// A StatusNotifierItem host showed up, which shows the icon from now on.
  LeftToHost,
}

struct Dock {
  connection: RustConnection,
  root: Window,
  depth: u8,
  visual: Visualid,
  screen_size: (i32, i32),
  atoms: Atoms,
  /// `_NET_SYSTEM_TRAY_Sn`, the selection the notification area owns.
  tray: Atom,
  gc: Gcontext,
  escape: Vec<Keycode>,
  manager: Option<Window>,
  icon: Option<Window>,
  size: (u16, u16),
  artwork: Artwork,
  /// The artwork scaled for the current size.
  cached: Option<(u32, Vec<u8>)>,
  app: WeakAppHandle,
  menu: Option<menu::Popup>,
  /// A press on the icon closed the menu; its release must not open it again.
  swallow_release: bool,
  done: bool,
}

impl Dock {
  fn open(app: WeakAppHandle, artwork: Artwork) -> Result<Self> {
    let (connection, number) = x11rb::connect(None).context("Cannot connect to the X display")?;
    let setup = connection.setup();
    let screen = setup
      .roots
      .get(number)
      .ok_or_else(|| anyhow!("The X display has no screen {number}"))?;
    if !bgrx_screen(setup, screen) {
      return Err(anyhow!(
        "The X screen's pixel layout is not 24-bit TrueColor BGRX, which the tray icon paints"
      ));
    }
    let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
    let screen_size = (
      i32::from(screen.width_in_pixels),
      i32::from(screen.height_in_pixels),
    );
    let (min_keycode, max_keycode) = (setup.min_keycode, setup.max_keycode);
    let atoms = Atoms::new(&connection)?.reply()?;
    let tray = connection
      .intern_atom(false, format!("_NET_SYSTEM_TRAY_S{number}").as_bytes())?
      .reply()?
      .atom;
    // The notification area announces itself to the root window's structure listeners.
    connection
      .change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
      )?
      .check()
      .context("Cannot listen for the X notification area")?;
    let gc = connection.generate_id()?;
    connection.create_gc(gc, root, &CreateGCAux::new())?;
    let mapping = connection
      .get_keyboard_mapping(min_keycode, max_keycode - min_keycode + 1)?
      .reply()?;
    let per_keycode = usize::from(mapping.keysyms_per_keycode).max(1);
    let escape = mapping
      .keysyms
      .chunks(per_keycode)
      .zip(min_keycode..=max_keycode)
      .filter(|(keysyms, _)| keysyms.contains(&KEYSYM_ESCAPE))
      .map(|(_, keycode)| keycode)
      .collect();
    Ok(Self {
      connection,
      root,
      depth,
      visual,
      screen_size,
      atoms,
      tray,
      gc,
      escape,
      manager: None,
      icon: None,
      size: (START_SIZE, START_SIZE),
      artwork,
      cached: None,
      app,
      menu: None,
      swallow_release: false,
      done: false,
    })
  }

  fn run(&mut self) -> Result<()> {
    if self.dock()? == Docking::LeftToHost {
      return Ok(());
    }
    while !self.done && !STOP.load(Ordering::Acquire) {
      let pending = match PENDING.lock() {
        Ok(mut pending) => pending.take(),
        Err(error) => return Err(anyhow!("XEmbed tray icon state poisoned: {error}")),
      };
      if let Some(artwork) = pending {
        self.artwork = artwork;
        self.cached = None;
        self.paint()?;
      }
      self.wait(TICK)?;
    }
    Ok(())
  }

  /// Asks the notification area, if there is one, to embed a fresh icon window.
  fn dock(&mut self) -> Result<Docking> {
    let owner = self
      .connection
      .get_selection_owner(self.tray)?
      .reply()?
      .owner;
    if owner == x11rb::NONE {
      tracing::info!("No X notification area yet; the tray icon docks once one appears");
      return Ok(Docking::Waiting);
    }
    match host_present_now() {
      Ok(true) => {
        tracing::info!("A StatusNotifierItem host appeared; it shows the tray icon from now on");
        self.done = true;
        return Ok(Docking::LeftToHost);
      },
      Ok(false) => {},
      Err(error) => tracing::warn!(%error, "Cannot ask the session bus for a tray host"),
    }
    // Its destruction means the panel went away (or restarts) and the icon must dock again.
    let watched = self
      .connection
      .change_window_attributes(
        owner,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
      )?
      .check();
    if let Err(error) = watched {
      tracing::info!(%error, "The X notification area went away before the icon docked");
      return Ok(Docking::Waiting);
    }
    self.request_dock(owner)
  }

  /// Creates the icon window and asks `owner` to embed it. An owner that is gone by then leaves
  /// the icon waiting for the next notification area.
  fn request_dock(&mut self, owner: Window) -> Result<Docking> {
    let icon = self.connection.generate_id()?;
    self.connection.create_window(
      self.depth,
      icon,
      self.root,
      0,
      0,
      START_SIZE,
      START_SIZE,
      0,
      WindowClass::INPUT_OUTPUT,
      self.visual,
      &CreateWindowAux::new()
        // The panel shows through where the artwork is transparent.
        .background_pixmap(u32::from(BackPixmap::PARENT_RELATIVE))
        .event_mask(
          EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE,
        ),
    )?;
    let atoms = self.atoms;
    self.connection.change_property32(
      PropMode::REPLACE,
      icon,
      atoms._XEMBED_INFO,
      atoms._XEMBED_INFO,
      &[0, XEMBED_MAPPED],
    )?;
    self.connection.change_property8(
      PropMode::REPLACE,
      icon,
      atoms._NET_WM_NAME,
      atoms.UTF8_STRING,
      b"Flinch",
    )?;
    self.connection.change_property8(
      PropMode::REPLACE,
      icon,
      AtomEnum::WM_NAME,
      AtomEnum::STRING,
      b"Flinch",
    )?;
    self.connection.change_property8(
      PropMode::REPLACE,
      icon,
      AtomEnum::WM_CLASS,
      AtomEnum::STRING,
      b"flinch\0Flinch\0",
    )?;
    let request = ClientMessageEvent::new(
      32,
      owner,
      atoms._NET_SYSTEM_TRAY_OPCODE,
      [x11rb::CURRENT_TIME, REQUEST_DOCK, icon, 0, 0],
    );
    let asked = self
      .connection
      .send_event(false, owner, EventMask::NO_EVENT, request)?
      .check();
    if let Err(error) = asked {
      tracing::info!(%error, "The X notification area went away while the icon docked");
      self.connection.destroy_window(icon)?;
      return Ok(Docking::Waiting);
    }
    self.manager = Some(owner);
    self.icon = Some(icon);
    self.size = (START_SIZE, START_SIZE);
    tracing::info!("The tray icon asked to dock in the X notification area");
    Ok(Docking::Docked)
  }

  /// Takes the icon window down: after its embedder dies, the X server hands it back to the root,
  /// where it must not linger.
  fn undock(&mut self) {
    self.close_menu();
    if let Some(icon) = self.icon.take()
      && let Err(error) = self.connection.destroy_window(icon)
    {
      tracing::warn!(%error, "Cannot remove the old tray icon window");
    }
    self.manager = None;
  }

  /// Paints the artwork over what the panel shows behind the icon.
  fn paint(&mut self) -> Result<()> {
    let Some(icon) = self.icon else {
      return Ok(());
    };
    let (width, height) = self.size;
    if width == 0 || height == 0 {
      return Ok(());
    }
    self.connection.clear_area(false, icon, 0, 0, 0, 0)?;
    // An icon not shown yet has no pixels to read; its Expose paints it.
    let Ok(under) = self
      .connection
      .get_image(ImageFormat::Z_PIXMAP, icon, 0, 0, width, height, !0)?
      .reply()
    else {
      return Ok(());
    };
    let mut pixels = under.data;
    let (width, height) = (usize::from(width), usize::from(height));
    if pixels.len() != width * height * 4 {
      return Err(anyhow!(
        "The notification area's pixels are not 32 bits each ({} bytes for {width}x{height})",
        pixels.len()
      ));
    }
    let side = width.min(height) as u32;
    if self.cached.as_ref().is_none_or(|(size, _)| *size != side) {
      let art = scaled(&self.artwork, side).ok_or_else(|| anyhow!("Unreadable tray artwork"))?;
      self.cached = Some((side, art));
    }
    if let Some((_, art)) = &self.cached {
      compose(&mut pixels, width, height, art, side as usize);
    }
    self.connection.put_image(
      ImageFormat::Z_PIXMAP,
      icon,
      self.gc,
      width as u16,
      height as u16,
      0,
      0,
      0,
      self.depth,
      &pixels,
    )?;
    Ok(())
  }

  fn open_menu(&mut self, at: (i32, i32)) -> Result<()> {
    let Some(app) = self.app.upgrade() else {
      return Ok(());
    };
    let labels = crate::i18n::tray(&crate::i18n::get_lang(&app));
    let paused = crate::state::current_recording_session(&app).map(|session| session.paused);
    let delay = crate::config::Config::current(&app).capture_delay;
    let entries = super::tray::entries(labels, paused, delay);
    let area = match crate::x11::monitors() {
      Ok(monitors) => menu::area_around(at, &monitors, self.screen_size),
      Err(error) => {
        tracing::warn!(%error, "Cannot list the monitors for the tray menu");
        (0, 0, self.screen_size.0, self.screen_size.1)
      },
    };
    let popup = menu::Popup::open(
      &self.connection,
      menu::Target {
        root: self.root,
        depth: self.depth,
        visual: self.visual,
      },
      entries,
      labels.recent,
      at,
      area,
    )?;
    self.menu = Some(popup);
    Ok(())
  }

  fn close_menu(&mut self) {
    if let Some(menu) = self.menu.take() {
      menu.close(&self.connection);
    }
  }

  /// Runs a tray action on the UI thread, as a click in the native menu does.
  fn act(&self, id: String) {
    let Some(app) = self.app.upgrade() else {
      return;
    };
    let run = move || {
      if id == "idle-screenshot" {
        super::tray::left_click(app);
      } else {
        super::tray::dispatch(app, &id);
      }
    };
    if let Err(error) = flinch_settings::slint::invoke_from_event_loop(run) {
      tracing::error!(%error, "Cannot run the tray action");
    }
  }

  fn handle(&mut self, event: Event) -> Result<()> {
    let menu_window = self.menu.as_ref().map(menu::Popup::window);
    match event {
      Event::ClientMessage(message)
        if message.type_ == self.atoms.MANAGER && message.data.as_data32()[1] == self.tray =>
      {
        tracing::info!("An X notification area appeared");
        self.undock();
        self.dock()?;
      },
      Event::DestroyNotify(gone) if Some(gone.window) == self.manager => {
        tracing::info!("The X notification area went away; the icon docks again when it returns");
        self.undock();
      },
      Event::ConfigureNotify(change) if Some(change.window) == self.icon => {
        if (change.width, change.height) != self.size {
          self.size = (change.width, change.height);
          self.paint()?;
        }
      },
      Event::Expose(exposed) if exposed.count == 0 && Some(exposed.window) == self.icon => {
        self.paint()?;
      },
      Event::Expose(exposed) if exposed.count == 0 && Some(exposed.window) == menu_window => {
        if let Some(menu) = &mut self.menu {
          menu.paint(&self.connection)?;
        }
      },
      Event::ButtonPress(press) => {
        if let Some(menu) = &mut self.menu {
          let inside = press.event == menu.window()
            && menu.press(
              press.detail,
              (i32::from(press.event_x), i32::from(press.event_y)),
            );
          if !inside {
            self.swallow_release = Some(press.event) == self.icon;
            self.close_menu();
          }
        }
      },
      Event::ButtonRelease(release) if Some(release.event) == self.icon => {
        if std::mem::take(&mut self.swallow_release) {
          return Ok(());
        }
        match release.detail {
          BUTTON_LEFT => self.act("idle-screenshot".into()),
          BUTTON_RIGHT => {
            self.close_menu();
            self.open_menu((i32::from(release.root_x), i32::from(release.root_y)))?;
          },
          _ => {},
        }
      },
      Event::ButtonRelease(release) if Some(release.event) == menu_window => {
        let at = (i32::from(release.event_x), i32::from(release.event_y));
        let chosen = match &mut self.menu {
          Some(menu) => menu.release(&self.connection, release.detail, at)?,
          None => None,
        };
        if let Some(id) = chosen {
          self.close_menu();
          self.act(id);
        }
      },
      Event::MotionNotify(motion) if Some(motion.event) == menu_window => {
        if let Some(menu) = &mut self.menu {
          menu.hover(
            &self.connection,
            Some((i32::from(motion.event_x), i32::from(motion.event_y))),
          )?;
        }
      },
      Event::LeaveNotify(left) if Some(left.event) == menu_window => {
        if let Some(menu) = &mut self.menu {
          menu.hover(&self.connection, None)?;
        }
      },
      Event::KeyPress(key) if self.menu.is_some() && self.escape.contains(&key.detail) => {
        self.close_menu();
      },
      Event::Error(error) => tracing::warn!(?error, "The X display refused a tray request"),
      _ => {},
    }
    Ok(())
  }

  /// Waits up to `timeout` for the X display, then handles what arrived.
  fn wait(&mut self, timeout: Duration) -> Result<()> {
    self.connection.flush()?;
    {
      let fd = self.connection.stream().as_fd();
      let mut fds = [rustix::event::PollFd::new(
        &fd,
        rustix::event::PollFlags::IN,
      )];
      let timeout = rustix::event::Timespec {
        tv_sec: timeout.as_secs() as i64,
        tv_nsec: i64::from(timeout.subsec_nanos()),
      };
      match rustix::event::poll(&mut fds, Some(&timeout)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {},
        Err(error) => return Err(error.into()),
      }
    }
    while let Some(event) = self.connection.poll_for_event()? {
      self.handle(event)?;
    }
    Ok(())
  }

  fn close(mut self) {
    self.undock();
    if let Err(error) = self.connection.free_gc(self.gc) {
      tracing::debug!(%error, "Cannot free the tray icon's graphics context");
    }
    if let Err(error) = self.connection.flush() {
      tracing::debug!(%error, "Cannot flush the tray icon's last requests");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_artwork_is_laid_over_the_panel_with_its_alpha() {
    // A 2x1 panel, grey, and a centred 1x1 icon: half-transparent red, premultiplied.
    let mut panel = vec![100, 100, 100, 0, 100, 100, 100, 0];
    compose(&mut panel, 2, 1, &[128, 0, 0, 128], 1);
    assert_eq!(
      &panel[..4],
      &[50, 50, 178, 0],
      "BGRX: red rises, the rest dims"
    );
    assert_eq!(
      &panel[4..],
      &[100, 100, 100, 0],
      "outside the icon nothing changes"
    );
    // An opaque pixel replaces the panel outright; a clear one leaves it.
    let mut panel = vec![9, 9, 9, 0];
    compose(&mut panel, 1, 1, &[10, 20, 30, 255], 1);
    assert_eq!(panel, [30, 20, 10, 0]);
    let mut panel = vec![9, 9, 9, 0];
    compose(&mut panel, 1, 1, &[0, 0, 0, 0], 1);
    assert_eq!(panel, [9, 9, 9, 0]);
  }

  #[test]
  fn a_larger_icon_than_its_window_stays_inside_the_window() {
    let mut panel = vec![0; 2 * 2 * 4];
    compose(&mut panel, 2, 2, &[255; 3 * 3 * 4], 3);
    assert!(panel.chunks(4).all(|pixel| pixel[..3] == [255, 255, 255]));
  }

  #[test]
  fn the_scaled_artwork_is_premultiplied_and_never_brighter_than_its_alpha() {
    let artwork = Artwork {
      rgba: [255, 255, 255, 64].repeat(4 * 4),
      width: 4,
      height: 4,
    };
    let art = scaled(&artwork, 2).unwrap();
    assert_eq!(art.len(), 2 * 2 * 4);
    for pixel in art.chunks(4) {
      assert_eq!(pixel[3], 64);
      assert!(pixel[..3].iter().all(|&channel| channel == 64), "{pixel:?}");
    }
    let real = super::super::icon::load_tray_icon()
      .map(|image| Artwork::from_image(&image))
      .unwrap();
    let art = scaled(&real, 22).unwrap();
    assert!(
      art
        .chunks(4)
        .all(|pixel| pixel[..3].iter().all(|&c| c <= pixel[3]))
    );
    assert!(
      art.chunks(4).any(|pixel| pixel[3] == 0),
      "the corners stay clear"
    );
    assert!(art.chunks(4).any(|pixel| pixel[3] > 200), "the mark shows");
  }

  #[test]
  fn unsized_artwork_is_refused() {
    let artwork = Artwork {
      rgba: vec![0; 7],
      width: 4,
      height: 4,
    };
    assert_eq!(scaled(&artwork, 2), None);
  }

  /// Docks into a stand-in notification area on a real X display, then follows its departure
  /// and return. Run with `DISPLAY` set: `cargo test -- --ignored the_icon_docks`.
  #[test]
  #[ignore = "needs an X display"]
  fn the_icon_docks_with_the_notification_area_and_docks_again_after_it_returns() {
    crate::app::runtime::test_runtime();
    let app = AppHandle::isolated(Default::default(), std::path::PathBuf::new());
    let tray = StandIn::own().unwrap();
    let mut dock = Dock::open(app.downgrade(), test_artwork()).unwrap();
    assert_eq!(dock.dock().unwrap(), Docking::Docked);
    let window = tray.dock_request().unwrap();
    assert_eq!(Some(window), dock.icon);
    drop(tray);
    for _ in 0..20 {
      dock.wait(TICK).unwrap();
      if dock.icon.is_none() {
        break;
      }
    }
    assert_eq!(
      dock.icon, None,
      "the icon leaves with its notification area"
    );
    let tray = StandIn::own().unwrap();
    for _ in 0..20 {
      dock.wait(TICK).unwrap();
      if dock.icon.is_some() {
        break;
      }
    }
    let window = tray.dock_request().unwrap();
    assert_eq!(
      Some(window),
      dock.icon,
      "the icon docks again when a new one announces itself"
    );
    dock.close();
  }

  /// The panel dies between the checks and the dock request: the icon waits for the next one
  /// instead of ending the tray thread.
  #[test]
  #[ignore = "needs an X display"]
  fn the_icon_waits_when_the_notification_area_dies_while_docking() {
    crate::app::runtime::test_runtime();
    let app = AppHandle::isolated(Default::default(), std::path::PathBuf::new());
    let mut dock = Dock::open(app.downgrade(), test_artwork()).unwrap();
    // An id no window was created with, as a destroyed panel's is.
    let gone = dock.connection.generate_id().unwrap();
    assert_eq!(dock.request_dock(gone).unwrap(), Docking::Waiting);
    assert_eq!((dock.icon, dock.manager), (None, None));
    let tray = StandIn::own().unwrap();
    for _ in 0..20 {
      dock.wait(TICK).unwrap();
      if dock.icon.is_some() {
        break;
      }
    }
    assert_eq!(Some(tray.dock_request().unwrap()), dock.icon);
    dock.close();
  }

  fn test_artwork() -> Artwork {
    Artwork {
      rgba: [200, 30, 30, 255].repeat(8 * 8),
      width: 8,
      height: 8,
    }
  }

  /// A notification area: owns the selection, announces itself and reads dock requests.
  struct StandIn {
    connection: RustConnection,
    opcode: Atom,
  }

  impl StandIn {
    fn own() -> Result<Self> {
      let (connection, number) = x11rb::connect(None)?;
      let root = connection.setup().roots[number].root;
      let atoms = Atoms::new(&connection)?.reply()?;
      let selection = connection
        .intern_atom(false, format!("_NET_SYSTEM_TRAY_S{number}").as_bytes())?
        .reply()?
        .atom;
      let window = connection.generate_id()?;
      connection.create_window(
        0,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
      )?;
      connection.set_selection_owner(window, selection, x11rb::CURRENT_TIME)?;
      let announce = ClientMessageEvent::new(
        32,
        root,
        atoms.MANAGER,
        [x11rb::CURRENT_TIME, selection, window, 0, 0],
      );
      connection.send_event(false, root, EventMask::STRUCTURE_NOTIFY, announce)?;
      connection.flush()?;
      Ok(Self {
        connection,
        opcode: atoms._NET_SYSTEM_TRAY_OPCODE,
      })
    }

    /// The window of the first dock request.
    fn dock_request(&self) -> Result<Window> {
      for _ in 0..50 {
        while let Some(event) = self.connection.poll_for_event()? {
          if let Event::ClientMessage(message) = event {
            let data = message.data.as_data32();
            if message.type_ == self.opcode && data[1] == REQUEST_DOCK {
              return Ok(data[2]);
            }
          }
        }
        std::thread::sleep(Duration::from_millis(50));
      }
      Err(anyhow!("No dock request"))
    }
  }
}
