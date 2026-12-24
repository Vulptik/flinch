//! Wayland's drag, on the window's own connection: a compositor starts one only from the surface
//! that was pressed, with that press's serial. winit keeps the serial to itself, so while History is
//! open a second pointer object on the same connection, with its own event queue, sees the same
//! presses. winit reads the connection; a timer hands this queue what arrived for it.

use super::Picture;
use crate::wayland_shm::shm_buffer;
use anyhow::{Context, Result, anyhow};
use flinch_settings::slint::{self, ComponentHandle, winit_030::WinitWindowAccessor};
use flinch_settings::ui::RecentCapturesWindow;
use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use wayland_client::{
  Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
  backend::{Backend, ObjectId},
  delegate_noop, event_created_child,
  globals::{GlobalListContents, registry_queue_init},
  protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
  },
};

const URI_LIST: &str = "text/uri-list";
/// `BTN_LEFT` from the kernel's input codes.
const LEFT: u32 = 0x110;
/// How often the queue is emptied while History is only open, and while a drag waits for answers.
const IDLE_TICK: Duration = Duration::from_millis(200);
const DRAG_TICK: Duration = Duration::from_millis(15);
/// The window's native side appears shortly after it shows.
const ATTACH_TICK: Duration = Duration::from_millis(50);
const ATTACH_TRIES: u32 = 60;

struct Seat {
  seat: wl_seat::WlSeat,
  device: wl_data_device::WlDataDevice,
}

/// What this queue's events told.
#[derive(Default)]
struct State {
  /// Each seat's pointer, while it has one.
  pointers: Vec<Option<wl_pointer::WlPointer>>,
  /// The seat whose left button is down, and the press's serial.
  press: Option<(usize, u32)>,
  /// The file's name as the target reads it.
  list: String,
  ended: bool,
  /// A drag passing over Flinch's own windows, which take none.
  offer: Option<wl_data_offer::WlDataOffer>,
}

/// The dragged picture; its memory stays until the compositor is done with it.
struct Icon {
  surface: wl_surface::WlSurface,
  buffer: wl_buffer::WlBuffer,
  _memory: memmap2::MmapMut,
}

struct Drag {
  source: wl_data_source::WlDataSource,
  icon: Option<Icon>,
}

impl Drop for Drag {
  fn drop(&mut self) {
    // Destroying the source of a drag still under way cancels it.
    self.source.destroy();
    if let Some(icon) = self.icon.take() {
      icon.surface.destroy();
      icon.buffer.destroy();
    }
  }
}

struct Link {
  drag: Option<Drag>,
  seats: Vec<Seat>,
  manager: wl_data_device_manager::WlDataDeviceManager,
  compositor: wl_compositor::WlCompositor,
  shm: wl_shm::WlShm,
  state: State,
  queue: EventQueue<State>,
  connection: Connection,
}

impl Drop for Link {
  fn drop(&mut self) {
    self.drag = None;
    for pointer in self.state.pointers.drain(..).flatten() {
      release(&pointer);
    }
    for seat in &self.seats {
      seat.device.release();
      if seat.seat.version() >= 5 {
        seat.seat.release();
      }
    }
    if let Err(error) = self.connection.flush() {
      tracing::debug!(%error, "Cannot flush the end of the drag connection");
    }
  }
}

fn release(pointer: &wl_pointer::WlPointer) {
  if pointer.version() >= 3 {
    pointer.release();
  }
}

thread_local! {
  static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
  static PUMP: slint::Timer = slint::Timer::default();
}

pub(super) fn attach(window: &RecentCapturesWindow) {
  if LINK.with(|link| link.borrow().is_some()) {
    return;
  }
  let window = window.as_weak();
  let mut tries = 0;
  PUMP.with(|pump| {
    pump.start(slint::TimerMode::Repeated, ATTACH_TICK, move || {
      if LINK.with(|link| link.borrow().is_some()) {
        pump_events();
        return;
      }
      let Some(display) = window.upgrade().and_then(|window| display_of(&window)) else {
        tries += 1;
        if tries >= ATTACH_TRIES {
          tracing::warn!("History has no Wayland window; captures cannot be dragged out");
          PUMP.with(slint::Timer::stop);
        }
        return;
      };
      match Link::new(display) {
        Ok(link) => {
          LINK.with(|slot| *slot.borrow_mut() = Some(link));
          PUMP.with(|pump| pump.set_interval(IDLE_TICK));
        },
        Err(error) => {
          tracing::warn!(error = %format!("{error:#}"), "Captures cannot be dragged out of History");
          PUMP.with(slint::Timer::stop);
        },
      }
    });
  });
}

pub(super) fn detach() {
  PUMP.with(slint::Timer::stop);
  if let Some(link) = LINK.with(|link| link.borrow_mut().take())
    && link.drag.is_some()
  {
    super::super::recent_window::drag_ended(Ok(()));
  }
}

/// The drag starts once the window is done with the pointer event that asked for it.
pub(super) fn start(
  window: &RecentCapturesWindow,
  path: &Path,
  picture: Option<Picture>,
) -> Result<(), String> {
  let list = super::uri_list(path)?;
  let window = window.as_weak();
  slint::Timer::single_shot(Duration::ZERO, move || {
    let Some(window) = window.upgrade() else {
      return;
    };
    let started = surface_of(&window)
      .context("History has no Wayland surface")
      .and_then(|surface| {
        LINK.with(|link| {
          link
            .borrow_mut()
            .as_mut()
            .context("No connection to drag with")?
            .begin(surface, list, picture, window.window().scale_factor())
        })
      });
    match started {
      Ok(true) => {
        PUMP.with(|pump| pump.set_interval(DRAG_TICK));
        super::release_pointer(&window);
      },
      // Let go before the drag began.
      Ok(false) => super::super::recent_window::drag_ended(Ok(())),
      Err(error) => super::super::recent_window::drag_ended(Err(format!("{error:#}"))),
    }
  });
  Ok(())
}

fn pump_events() {
  let ended = LINK.with(|link| {
    let mut link = link.borrow_mut();
    let link = link.as_mut()?;
    if let Err(error) = link.queue.dispatch_pending(&mut link.state) {
      link.drag = None;
      return Some(Err(error.to_string()));
    }
    // A mouse just plugged in was asked for its presses.
    if let Err(error) = link.connection.flush() {
      tracing::debug!(%error, "Cannot flush the drag connection");
    }
    if link.drag.is_some() && link.state.ended {
      link.drag = None;
      if let Err(error) = link.connection.flush() {
        tracing::debug!(%error, "Cannot flush the end of a drag");
      }
      return Some(Ok(()));
    }
    None
  });
  if let Some(result) = ended {
    if result.is_ok() {
      PUMP.with(|pump| pump.set_interval(IDLE_TICK));
    } else {
      PUMP.with(slint::Timer::stop);
    }
    super::super::recent_window::drag_ended(result);
  }
}

type Pointer = std::ptr::NonNull<std::ffi::c_void>;

fn display_of(window: &RecentCapturesWindow) -> Option<Pointer> {
  use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
  let handle = window
    .window()
    .with_winit_window(|window| window.display_handle().map(|handle| handle.as_raw()));
  match handle {
    Some(Ok(RawDisplayHandle::Wayland(handle))) => Some(handle.display),
    _ => None,
  }
}

fn surface_of(window: &RecentCapturesWindow) -> Option<Pointer> {
  use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
  let handle = window
    .window()
    .with_winit_window(|window| window.window_handle().map(|handle| handle.as_raw()));
  match handle {
    Some(Ok(RawWindowHandle::Wayland(handle))) => Some(handle.surface),
    _ => None,
  }
}

impl Link {
  fn new(display: Pointer) -> Result<Self> {
    // SAFETY: winit's display lives as long as its event loop; the link is dropped when History
    // closes and at shutdown, both before that ends.
    let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
    let connection = Connection::from_backend(backend);
    let (globals, mut queue) =
      registry_queue_init::<State>(&connection).context("Wayland registry")?;
    let handle = queue.handle();
    // Version 3 names the copy action and says when a drop is done.
    let manager = globals
      .bind::<wl_data_device_manager::WlDataDeviceManager, _, _>(&handle, 3..=3, ())
      .context("No drag and drop")?;
    let compositor = globals
      .bind::<wl_compositor::WlCompositor, _, _>(&handle, 1..=4, ())
      .context("No compositor")?;
    let shm = globals
      .bind::<wl_shm::WlShm, _, _>(&handle, 1..=1, ())
      .context("No shared memory")?;
    let seats: Vec<Seat> = globals
      .contents()
      .clone_list()
      .into_iter()
      .filter(|global| global.interface == "wl_seat")
      .enumerate()
      .map(|(index, global)| {
        let seat: wl_seat::WlSeat =
          globals
            .registry()
            .bind(global.name, global.version.min(5), &handle, index);
        Seat {
          device: manager.get_data_device(&seat, &handle, ()),
          seat,
        }
      })
      .collect();
    let mut state = State {
      pointers: vec![None; seats.len()],
      ..State::default()
    };
    // The seats answer with what they have, and those with a pointer are asked for it.
    queue
      .roundtrip(&mut state)
      .context("Wayland drag objects")?;
    connection.flush().context("Wayland pointers")?;
    Ok(Self {
      drag: None,
      seats,
      manager,
      compositor,
      shm,
      state,
      queue,
      connection,
    })
  }

  /// Starts the drag from the pressed surface; false when the button is already up.
  fn begin(
    &mut self,
    surface: Pointer,
    list: String,
    picture: Option<Picture>,
    scale: f32,
  ) -> Result<bool> {
    self
      .queue
      .dispatch_pending(&mut self.state)
      .context("Wayland pointer events")?;
    let Some((seat, serial)) = self.state.press else {
      return Ok(false);
    };
    let seat = self.seats.get(seat).context("Unknown seat")?;
    // SAFETY: the live surface of winit's window on this thread, used only for this request.
    let id =
      unsafe { ObjectId::from_ptr(wl_surface::WlSurface::interface(), surface.as_ptr().cast()) }
        .map_err(|_| anyhow!("The window's surface is not a Wayland surface"))?;
    let origin = wl_surface::WlSurface::from_id(&self.connection, id)
      .map_err(|_| anyhow!("The window's surface is gone"))?;
    let handle = self.queue.handle();
    let source = self.manager.create_data_source(&handle, ());
    source.offer(URI_LIST.to_owned());
    source.set_actions(wl_data_device_manager::DndAction::Copy);
    let icon = picture.and_then(|picture| match self.icon(&handle, &picture, scale) {
      Ok(icon) => Some(icon),
      Err(error) => {
        tracing::debug!(error = %format!("{error:#}"), "Dragging without a picture");
        None
      },
    });
    self.state.list = list;
    self.state.ended = false;
    seat.device.start_drag(
      Some(&source),
      &origin,
      icon.as_ref().map(|icon| &icon.surface),
      serial,
    );
    // The surface becomes the drag's picture with the request above, and shows with its content.
    if let Some(icon) = &icon {
      icon.surface.attach(Some(&icon.buffer), 12, 12);
      icon.surface.damage(0, 0, i32::MAX, i32::MAX);
      icon.surface.commit();
    }
    self.drag = Some(Drag { source, icon });
    // The compositor keeps the pointer now, so the release never arrives here.
    self.state.press = None;
    self.connection.flush().context("Start the drag")?;
    Ok(true)
  }

  fn icon(&self, handle: &QueueHandle<State>, picture: &Picture, scale: f32) -> Result<Icon> {
    // Surfaces take whole scales since version 3, and only pictures that divide by them.
    let scale = if self.compositor.version() >= 3 {
      (scale as u32).max(1)
    } else {
      1
    };
    let (width, height) = (
      picture.width / scale * scale,
      picture.height / scale * scale,
    );
    anyhow::ensure!(width > 0 && height > 0, "The drag picture is too small");
    let (buffer, mut memory) = shm_buffer(
      &self.shm,
      handle,
      "flinch-drag",
      wl_shm::Format::Argb8888,
      (width, height, width * 4),
      (),
    )?;
    let pixels = picture.premultiplied_bgra();
    let row = width as usize * 4;
    for (to, from) in memory
      .chunks_exact_mut(row)
      .zip(pixels.chunks_exact(picture.width as usize * 4))
      .take(height as usize)
    {
      to.copy_from_slice(&from[..row]);
    }
    let surface = self.compositor.create_surface(handle, ());
    if scale > 1 {
      surface.set_buffer_scale(scale as i32);
    }
    Ok(Icon {
      surface,
      buffer,
      _memory: memory,
    })
  }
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

impl Dispatch<wl_seat::WlSeat, usize> for State {
  fn event(
    state: &mut Self,
    seat: &wl_seat::WlSeat,
    event: wl_seat::Event,
    index: &usize,
    _: &Connection,
    handle: &QueueHandle<Self>,
  ) {
    let wl_seat::Event::Capabilities {
      capabilities: WEnum::Value(capabilities),
    } = event
    else {
      return;
    };
    // Asking a seat without a pointer for one is a protocol error, which would end the whole app.
    let has_pointer = capabilities.contains(wl_seat::Capability::Pointer);
    let Some(slot) = state.pointers.get_mut(*index) else {
      return;
    };
    if has_pointer && slot.is_none() {
      *slot = Some(seat.get_pointer(handle, *index));
    } else if !has_pointer && let Some(pointer) = slot.take() {
      release(&pointer);
      state.press = None;
    }
  }
}

impl Dispatch<wl_pointer::WlPointer, usize> for State {
  fn event(
    state: &mut Self,
    _: &wl_pointer::WlPointer,
    event: wl_pointer::Event,
    seat: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let wl_pointer::Event::Button {
      serial,
      button: LEFT,
      state: button,
      ..
    } = event
    {
      state.press =
        (button == WEnum::Value(wl_pointer::ButtonState::Pressed)).then_some((*seat, serial));
    }
  }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
  fn event(
    state: &mut Self,
    _: &wl_data_device::WlDataDevice,
    event: wl_data_device::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    match event {
      // The clipboard's offers come here too; this device only drags.
      wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
      wl_data_device::Event::Enter { id, .. } => state.offer = id,
      wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
        if let Some(offer) = state.offer.take() {
          offer.destroy();
        }
      },
      _ => {},
    }
  }

  event_created_child!(State, wl_data_device::WlDataDevice, [
    wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
  ]);
}

impl Dispatch<wl_data_source::WlDataSource, ()> for State {
  fn event(
    state: &mut Self,
    _: &wl_data_source::WlDataSource,
    event: wl_data_source::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    match event {
      wl_data_source::Event::Send { mime_type, fd } if mime_type == URI_LIST => {
        // One short line, on a worker: a target that never reads must not hold up the window.
        let list = state.list.clone();
        let spawned = std::thread::Builder::new()
          .name("capture-drag".into())
          .spawn(move || {
            if let Err(error) = std::fs::File::from(fd).write_all(list.as_bytes()) {
              tracing::warn!(%error, "Cannot hand a dragged capture over");
            }
          });
        if let Err(error) = spawned {
          tracing::warn!(%error, "Cannot hand a dragged capture over");
        }
      },
      wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => state.ended = true,
      _ => {},
    }
  }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_data_offer::WlDataOffer);
