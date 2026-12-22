//! The recording border and toolbar on Linux. Wayland lets no ordinary window stay above the
//! others where it chooses, so both are layer-shell surfaces (`wlr-layer-shell`, which KDE Plasma
//! and wlroots compositors offer; GNOME has none and keeps the recording notice alone). Nothing
//! hides them from the screen share, so both sit outside the recorded area: the border just
//! outside its edges, and the shared toolbar (`recording_bar.rs`, painted with Skia in
//! `canvas.rs`) beside it where it fits, or nowhere. The toolbar is dragged by its grip, never
//! onto the recorded area. An X11 session, which has no layer shell, shows the same border and
//! toolbar as its own windows (`linux_x11.rs`).

use crate::overlay::skia_canvas as canvas;

#[path = "linux_x11.rs"]
mod x11;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::{
  Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
  backend::ObjectId,
  delegate_noop,
  globals::{GlobalListContents, registry_queue_init},
  protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
  },
};
use wayland_protocols::wp::cursor_shape::v1::client::{
  wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
  wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
  zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
  zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
  zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
  zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use crate::monitors::MonitorInfo;
use crate::overlay::recording_bar::{
  Click, HoverTarget, TOOLBAR_GAP, TimerTextStyle, ToolbarModel, paint_toolbar, toolbar_hover,
  toolbar_layout,
};
use crate::screenshot::annotations::RECT;

/// Space between the recorded area and the border, in logical pixels, so rounding at any scale
/// keeps the border out of the recording.
const GAP: i32 = 1;
/// The corner marks' thickness, as `selection_mark_rects` draws them.
const MARK: i32 = 3;
/// How often the toolbar follows the recorder while nothing moves.
const IDLE_TICK: Duration = Duration::from_millis(200);
/// How often it repaints while it animates.
const MOTION_TICK: Duration = Duration::from_millis(16);
/// The layer surfaces' namespace, which compositors may match rules against.
const NAMESPACE: &str = "flinch-recording";
/// The primary button, as evdev numbers it.
const BUTTON_LEFT: u32 = 0x110;

/// Shows the border and toolbar around `selection` (left, top, right, bottom, in the desktop
/// pixels monitors are listed in) until the recording stops. Fails at once where the desktop has
/// no layer shell, leaving the recording to its notice and the tray.
pub(super) async fn show(
  selection: (f64, f64, f64, f64),
  start_time: Instant,
  controls: Arc<crate::state::RecordingControls>,
  lang: String,
  style: TimerTextStyle,
) -> Result<()> {
  let (sender, receiver) = tokio::sync::oneshot::channel();
  std::thread::Builder::new()
    .name("flinch-recording-hud".into())
    .spawn(move || {
      // An X11 session has no layer shell: its own windows stand in for the layer surfaces.
      if crate::x11::session() {
        match x11::Hud::open(selection, start_time, controls, lang, style) {
          Ok(hud) => {
            if sender.send(Ok(())).is_ok() {
              hud.run();
            }
          },
          Err(error) => {
            let _ = sender.send(Err(error));
          },
        }
        return;
      }
      match Hud::open(selection, start_time, controls, lang, style) {
        Ok(hud) => {
          if sender.send(Ok(())).is_ok() {
            hud.run();
          }
        },
        Err(error) => {
          let _ = sender.send(Err(error));
        },
      }
    })
    .context("Cannot start the recording border")?;
  receiver
    .await
    .map_err(|_| anyhow!("The recording border stopped before it showed"))?
}

/// Where the recording sits on its output, in that output's logical pixels.
#[derive(Debug, PartialEq)]
struct Placement {
  output: String,
  /// The output's logical size.
  size: (i32, i32),
  /// The recorded area, rounded outward.
  region: RECT,
  /// The output's top-left in the desktop's pixels (X11 places windows there).
  origin: (i32, i32),
}

/// The output under the middle of `selection` and the area's place on it. A fraction of a
/// logical pixel rounds outward, so the border never covers recorded pixels.
fn placement(
  selection: (f64, f64, f64, f64),
  monitors: &[(Option<String>, MonitorInfo)],
) -> Result<Placement> {
  let (left, top, right, bottom) = selection;
  let center = (
    ((left + right) / 2.0).floor() as i32,
    ((top + bottom) / 2.0).floor() as i32,
  );
  let (name, monitor) = monitors
    .iter()
    .find_map(|(name, monitor)| {
      name
        .as_ref()
        .filter(|_| monitor.contains_point(center.0, center.1))
        .map(|name| (name, monitor))
    })
    .ok_or_else(|| anyhow!("No named output shows the recorded area"))?;
  let scale = if monitor.dpi_scale.is_finite() && monitor.dpi_scale > 0.0 {
    monitor.dpi_scale
  } else {
    1.0
  };
  let logical = |value: f64, origin: i32| (value - f64::from(origin)) / scale;
  Ok(Placement {
    output: name.clone(),
    origin: (monitor.x, monitor.y),
    size: (monitor.logical_width as i32, monitor.logical_height as i32),
    region: RECT {
      left: logical(left, monitor.x).floor() as i32,
      top: logical(top, monitor.y).floor() as i32,
      right: logical(right, monitor.x).ceil() as i32,
      bottom: logical(bottom, monitor.y).ceil() as i32,
    },
  })
}

/// The recorded area fills its output. The border and toolbar stay outside the area so they are
/// never recorded, so they have nowhere to go: the recording runs without them.
#[derive(Debug)]
pub(crate) struct FillsOutput;

impl std::fmt::Display for FillsOutput {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("The recorded area fills its screen, leaving no room for the toolbar")
  }
}

impl std::error::Error for FillsOutput {}

/// The border's full extent around `region`, and the part of it on an output of `size`; `None`
/// when the area fills the output and leaves the border no room.
fn border_bounds(region: RECT, size: (i32, i32)) -> Option<(RECT, RECT)> {
  if region.left <= 0 && region.top <= 0 && region.right >= size.0 && region.bottom >= size.1 {
    return None;
  }
  let grow = GAP + MARK;
  let outer = RECT {
    left: region.left - grow,
    top: region.top - grow,
    right: region.right + grow,
    bottom: region.bottom + grow,
  };
  let shown = RECT {
    left: outer.left.max(0),
    top: outer.top.max(0),
    right: outer.right.min(size.0),
    bottom: outer.bottom.min(size.1),
  };
  (shown.right > shown.left && shown.bottom > shown.top).then_some((outer, shown))
}

/// Paints the border as the Windows recording overlay does, faint edges with solid corner
/// marks, into `pixels` (premultiplied BGRA rows `stride` bytes apart) covering `shown` at
/// `scale` pixels per logical pixel.
fn paint_border(pixels: &mut [u8], stride: usize, outer: RECT, shown: RECT, scale: i32) {
  let accent = crate::overlay::palette::ACCENT;
  let mut fill = |rect: RECT, alpha: u8| {
    let clip = |value: i32, low: i32, high: i32| value.clamp(low, high);
    let left = clip(rect.left, shown.left, shown.right) - shown.left;
    let right = clip(rect.right, shown.left, shown.right) - shown.left;
    let top = clip(rect.top, shown.top, shown.bottom) - shown.top;
    let bottom = clip(rect.bottom, shown.top, shown.bottom) - shown.top;
    let premultiply = |channel: u8| (u16::from(channel) * u16::from(alpha) / 255) as u8;
    let pixel = [
      premultiply(accent[2]),
      premultiply(accent[1]),
      premultiply(accent[0]),
      alpha,
    ];
    for y in (top * scale)..(bottom * scale) {
      let row = y as usize * stride;
      for x in (left * scale)..(right * scale) {
        let at = row + x as usize * 4;
        if let Some(target) = pixels.get_mut(at..at + 4) {
          target.copy_from_slice(&pixel);
        }
      }
    }
  };
  for edge in [
    RECT {
      bottom: outer.top + 1,
      ..outer
    },
    RECT {
      top: outer.bottom - 1,
      ..outer
    },
    RECT {
      right: outer.left + 1,
      ..outer
    },
    RECT {
      left: outer.right - 1,
      ..outer
    },
  ] {
    fill(edge, 64);
  }
  for mark in crate::overlay::core::marks::selection_mark_rects(outer, false) {
    fill(mark, 255);
  }
}

/// Whether two rects share any pixel.
fn overlaps(a: RECT, b: RECT) -> bool {
  a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// Where a toolbar of `size` dragged to `proposed` lands: kept on an output of `output` size and
/// off `avoid`, or `None` to stay where it was.
fn drag_target(
  proposed: (i32, i32),
  size: (i32, i32),
  output: (i32, i32),
  avoid: RECT,
) -> Option<(i32, i32)> {
  let x = proposed.0.clamp(0, (output.0 - size.0).max(0));
  let y = proposed.1.clamp(0, (output.1 - size.1).max(0));
  let bounds = RECT {
    left: x,
    top: y,
    right: x + size.0,
    bottom: y + size.1,
  };
  (!overlaps(bounds, avoid)).then_some((x, y))
}

/// One layer surface and the buffer it shows.
struct Layer {
  surface: wl_surface::WlSurface,
  layer: ZwlrLayerSurfaceV1,
  /// Its index among the layer surfaces, for its configures.
  index: usize,
  buffer: Option<(wl_buffer::WlBuffer, memmap2::MmapMut)>,
}

impl Layer {
  fn destroy(self) {
    self.layer.destroy();
    self.surface.destroy();
    if let Some((buffer, _)) = self.buffer {
      buffer.destroy();
    }
  }
}

/// A toolbar buffer: the compositor reads it from attach until it releases it.
struct Frame {
  buffer: wl_buffer::WlBuffer,
  memory: memmap2::MmapMut,
  /// Physical size.
  size: (i32, i32),
}

/// The toolbar's surface, two buffers to take turns with, and where it sits.
struct Toolbar {
  layer: Layer,
  frames: Vec<Frame>,
  /// Top-left on the output, logical.
  position: (i32, i32),
  /// Configures seen when its size last changed; it paints once a newer one arrives.
  sized_at: u32,
}

/// A grip drag, in the output's logical pixels: the pointer's place when pressed and now, and
/// the toolbar's place when pressed.
#[derive(Clone, Copy)]
struct Drag {
  pressed: (f64, f64),
  pointer: (f64, f64),
  start: (i32, i32),
  /// The compositor sends relative motion for this pointer, so positions are not used: Sway
  /// gives them from where the toolbar was when the button went down, KWin from where it is.
  relative: bool,
}

/// What the pointer did over the toolbar, in its logical pixels.
enum Pointer {
  Enter {
    serial: u32,
    at: (f64, f64),
  },
  Motion {
    at: (f64, f64),
  },
  /// Relative motion, which means the same on every compositor.
  Moved {
    by: (f64, f64),
  },
  Leave,
  Press,
  Release,
}

/// What arrives on the event queue.
#[derive(Default)]
struct State {
  /// Each output's name and integer scale, by binding order.
  outputs: Vec<(Option<String>, i32)>,
  /// How many configures each layer surface (by index) has had.
  configures: Vec<u32>,
  /// The compositor took a surface away.
  closed: bool,
  /// Toolbar buffers the compositor still reads, by index.
  busy: Vec<bool>,
  toolbar: Option<ObjectId>,
  /// Whether the pointer is over the toolbar.
  inside: bool,
  pointer: Vec<Pointer>,
  /// Whether the seat has a pointer now.
  seat_pointer: bool,
}

struct Hud {
  connection: Connection,
  queue: EventQueue<State>,
  handle: QueueHandle<State>,
  state: State,
  compositor: wl_compositor::WlCompositor,
  shell: ZwlrLayerShellV1,
  shm: wl_shm::WlShm,
  output: wl_output::WlOutput,
  scale: i32,
  output_size: (i32, i32),
  /// The border's extent: the toolbar stays off it.
  avoid: RECT,
  border: Option<Layer>,
  toolbar: Option<Toolbar>,
  model: ToolbarModel,
  kit: canvas::Kit,
  seat: Option<wl_seat::WlSeat>,
  shapes: Option<WpCursorShapeManagerV1>,
  pointer: Option<wl_pointer::WlPointer>,
  cursor: Option<WpCursorShapeDeviceV1>,
  relatives: Option<ZwpRelativePointerManagerV1>,
  relative: Option<ZwpRelativePointerV1>,
  /// The pointer's last place on the toolbar, and the serial that entered it.
  hover_at: Option<(f64, f64)>,
  enter_serial: u32,
  drag: Option<Drag>,
  controls: Arc<crate::state::RecordingControls>,
  /// The timer's text: elapsed time, or a GIF's time toward its limit.
  style: TimerTextStyle,
}

impl Hud {
  fn open(
    selection: (f64, f64, f64, f64),
    start_time: Instant,
    controls: Arc<crate::state::RecordingControls>,
    lang: String,
    style: TimerTextStyle,
  ) -> Result<Self> {
    let connection = Connection::connect_to_env().context("No Wayland session")?;
    let (globals, mut queue) =
      registry_queue_init::<State>(&connection).context("Cannot list the Wayland globals")?;
    let handle = queue.handle();
    let shell: ZwlrLayerShellV1 = globals
      .bind(&handle, 1..=4, ())
      .context("This desktop keeps no surfaces above other windows (no layer shell)")?;
    let compositor: wl_compositor::WlCompositor = globals
      .bind(&handle, 4..=6, ())
      .context("No Wayland compositor")?;
    let shm: wl_shm::WlShm = globals
      .bind(&handle, 1..=1, ())
      .context("No shared memory")?;
    // The toolbar still shows without a pointer or cursor shapes; it just cannot be used or
    // shows the compositor's own cursor.
    let seat: Option<wl_seat::WlSeat> = globals.bind(&handle, 1..=7, ()).ok();
    let shapes: Option<WpCursorShapeManagerV1> = globals.bind(&handle, 1..=1, ()).ok();
    let relatives: Option<ZwpRelativePointerManagerV1> = globals.bind(&handle, 1..=1, ()).ok();
    let mut state = State::default();
    let outputs: Vec<wl_output::WlOutput> = globals.contents().with_list(|list| {
      list
        .iter()
        .filter(|global| global.interface == wl_output::WlOutput::interface().name)
        .enumerate()
        .map(|(index, global)| {
          globals.registry().bind::<wl_output::WlOutput, _, _>(
            global.name,
            global.version.min(4),
            &handle,
            index,
          )
        })
        .collect()
    });
    state.outputs = vec![(None, 1); outputs.len()];
    queue
      .roundtrip(&mut state)
      .context("Cannot read the outputs")?;

    let monitors = crate::monitors::named_monitors().map_err(|error| anyhow!(error))?;
    let placement = placement(selection, &monitors)?;
    let (output, scale) = outputs
      .iter()
      .zip(&state.outputs)
      .find(|(_, (name, _))| name.as_deref() == Some(placement.output.as_str()))
      .map(|(output, (_, scale))| (output.clone(), (*scale).max(1)))
      .ok_or_else(|| anyhow!("Output {} is gone", placement.output))?;
    let (outer, shown) = border_bounds(placement.region, placement.size).ok_or(FillsOutput)?;

    let mut kit = canvas::Kit::new()?;
    let mut model = ToolbarModel::new(start_time, lang);
    if let Some(metrics) = model.refit(&mut kit, style)? {
      model.metrics = metrics;
    }
    let mut hud = Self {
      connection,
      queue,
      handle,
      state,
      compositor,
      shell,
      shm,
      output,
      scale,
      output_size: placement.size,
      avoid: outer,
      border: None,
      toolbar: None,
      model,
      kit,
      seat,
      shapes,
      pointer: None,
      cursor: None,
      relatives,
      relative: None,
      hover_at: None,
      enter_serial: 0,
      drag: None,
      controls,
      style,
    };
    hud.sync_pointer();
    let border = hud.open_layer(shown, true);
    hud.border = Some(border);
    hud.wait_configured(0)?;
    hud.paint_border(outer, shown)?;
    let size = (hud.model.metrics.width, hud.model.metrics.height);
    match crate::overlay::core::placement::toolbar_spot_outside(
      (0, 0, placement.size.0, placement.size.1),
      (outer.left, outer.top, outer.right, outer.bottom),
      size,
      TOOLBAR_GAP,
    ) {
      Some(position) => {
        let bounds = RECT {
          left: position.0,
          top: position.1,
          right: position.0 + size.0,
          bottom: position.1 + size.1,
        };
        let layer = hud.open_layer(bounds, false);
        hud.state.toolbar = Some(layer.surface.id());
        hud.toolbar = Some(Toolbar {
          layer,
          frames: Vec::new(),
          position,
          sized_at: 0,
        });
        hud.wait_configured(1)?;
        hud.paint_toolbar()?;
      },
      None => tracing::info!("No room beside the recorded area for the recording toolbar"),
    }
    hud
      .connection
      .flush()
      .context("Cannot show the recording border")?;
    Ok(hud)
  }

  /// A layer surface over the output at `bounds` (logical), above every window and moving
  /// nothing aside; `click_through` passes the pointer to what lies beneath.
  fn open_layer(&mut self, bounds: RECT, click_through: bool) -> Layer {
    use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity};
    let index = self.state.configures.len();
    self.state.configures.push(0);
    let surface = self.compositor.create_surface(&self.handle, ());
    let layer = self.shell.get_layer_surface(
      &surface,
      Some(&self.output),
      zwlr_layer_shell_v1::Layer::Overlay,
      NAMESPACE.into(),
      &self.handle,
      index,
    );
    layer.set_anchor(Anchor::Top | Anchor::Left);
    layer.set_margin(bounds.top, 0, 0, bounds.left);
    layer.set_size(
      (bounds.right - bounds.left) as u32,
      (bounds.bottom - bounds.top) as u32,
    );
    // Measured from the output's edge, not from the space panels leave.
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    if click_through {
      let nothing = self.compositor.create_region(&self.handle, ());
      surface.set_input_region(Some(&nothing));
      nothing.destroy();
    }
    surface.set_buffer_scale(self.scale);
    surface.commit();
    Layer {
      surface,
      layer,
      index,
      buffer: None,
    }
  }

  /// Waits for the compositor to size layer surface `index`.
  fn wait_configured(&mut self, index: usize) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while self.state.configures.get(index).copied().unwrap_or(0) == 0 {
      if self.state.closed {
        bail!("The desktop closed the recording border");
      }
      if Instant::now() >= deadline {
        bail!("The desktop did not place the recording border");
      }
      self
        .queue
        .roundtrip(&mut self.state)
        .context("Lost the Wayland connection")?;
    }
    Ok(())
  }

  fn paint_border(&mut self, outer: RECT, shown: RECT) -> Result<()> {
    let width = (shown.right - shown.left) * self.scale;
    let height = (shown.bottom - shown.top) * self.scale;
    let stride = width as u32 * 4;
    let (buffer, mut memory) = crate::wayland_shm::shm_buffer(
      &self.shm,
      &self.handle,
      "flinch-recording-border",
      wl_shm::Format::Argb8888,
      (width as u32, height as u32, stride),
      (),
    )?;
    paint_border(&mut memory, stride as usize, outer, shown, self.scale);
    if let Some(border) = &mut self.border {
      border.surface.attach(Some(&buffer), 0, 0);
      border.surface.damage_buffer(0, 0, width, height);
      border.surface.commit();
      border.buffer = Some((buffer, memory));
    }
    Ok(())
  }

  /// Paints the toolbar when it looks different, into a buffer the compositor is not reading.
  fn paint_toolbar(&mut self) -> Result<()> {
    if let Some(metrics) = self.model.refit(&mut self.kit, self.style)? {
      self.resize_toolbar(metrics.width, metrics.height);
      self.model.metrics = metrics;
    }
    let Some(toolbar) = &mut self.toolbar else {
      return Ok(());
    };
    let configures = self
      .state
      .configures
      .get(toolbar.layer.index)
      .copied()
      .unwrap_or(0);
    if configures <= toolbar.sized_at {
      return Ok(());
    }
    // The position is the surface's, so moving never needs new pixels.
    if !self.model.needs_paint((0, 0)) {
      return Ok(());
    }
    let metrics = self.model.metrics;
    let size = (metrics.width * self.scale, metrics.height * self.scale);
    if toolbar.frames.iter().any(|frame| frame.size != size) {
      // A resized toolbar paints into new buffers; the old ones are not released any more.
      for frame in toolbar.frames.drain(..) {
        frame.buffer.destroy();
      }
      self.state.busy.clear();
    }
    let free = (0..toolbar.frames.len())
      .find(|index| !self.state.busy.get(*index).copied().unwrap_or(false));
    let index = match free {
      Some(index) => index,
      None if toolbar.frames.len() < 2 => {
        let index = toolbar.frames.len();
        let stride = size.0 as u32 * 4;
        let (buffer, memory) = crate::wayland_shm::shm_buffer(
          &self.shm,
          &self.handle,
          "flinch-recording-toolbar",
          wl_shm::Format::Argb8888,
          (size.0 as u32, size.1 as u32, stride),
          index,
        )?;
        toolbar.frames.push(Frame {
          buffer,
          memory,
          size,
        });
        index
      },
      // Both still on screen: the next tick paints.
      None => return Ok(()),
    };
    let frame = &mut toolbar.frames[index];
    {
      let mut surface = skia_safe::surfaces::wrap_pixels(
        &canvas::image_info(size.0, size.1),
        &mut frame.memory,
        size.0 as usize * 4,
        None,
      )
      .ok_or_else(|| anyhow!("Cannot draw into the toolbar buffer"))?;
      let painter = surface.canvas();
      painter.clear(skia_safe::Color::TRANSPARENT);
      painter.scale((self.scale as f32, self.scale as f32));
      let now = Instant::now();
      let animation = self.model.animation(now);
      painter.save_layer_alpha(None, u32::from(animation.opacity));
      paint_toolbar(
        &mut canvas::SkiaCanvas {
          canvas: painter,
          kit: &mut self.kit,
        },
        toolbar_layout(metrics, 0, 0),
        metrics,
        self.model.hover,
        self.model.is_paused(),
        self.model.elapsed(now),
        self.style,
        &self.model.lang,
        self.model.phase,
        self.model.pulse_alpha(now),
        self.model.pressed_target(now),
        &animation,
      )?;
      painter.restore();
    }
    if self.state.busy.len() <= index {
      self.state.busy.resize(index + 1, false);
    }
    self.state.busy[index] = true;
    let surface = &toolbar.layer.surface;
    surface.attach(Some(&frame.buffer), 0, 0);
    surface.damage_buffer(0, 0, size.0, size.1);
    surface.commit();
    Ok(())
  }

  /// Gives the toolbar a new size, keeping its right edge where it can, as Windows does.
  fn resize_toolbar(&mut self, width: i32, height: i32) {
    let Some(toolbar) = &mut self.toolbar else {
      return;
    };
    let old = self.model.metrics.width;
    let proposed = (toolbar.position.0 + old - width, toolbar.position.1);
    let position = drag_target(proposed, (width, height), self.output_size, self.avoid)
      .or_else(|| {
        crate::overlay::core::placement::toolbar_spot_outside(
          (0, 0, self.output_size.0, self.output_size.1),
          (
            self.avoid.left,
            self.avoid.top,
            self.avoid.right,
            self.avoid.bottom,
          ),
          (width, height),
          TOOLBAR_GAP,
        )
      })
      .unwrap_or(toolbar.position);
    toolbar.position = position;
    toolbar.sized_at = self
      .state
      .configures
      .get(toolbar.layer.index)
      .copied()
      .unwrap_or(0);
    toolbar.layer.layer.set_size(width as u32, height as u32);
    toolbar.layer.layer.set_margin(position.1, 0, 0, position.0);
    toolbar.layer.surface.commit();
  }

  /// Takes the seat's pointer when it has one and lets it go when it leaves (a mouse unplugged
  /// or a wireless one reconnecting): a pointer kept across that gets no more events.
  fn sync_pointer(&mut self) {
    if self.state.seat_pointer == self.pointer.is_some() {
      return;
    }
    if self.state.seat_pointer {
      let Some(seat) = &self.seat else {
        return;
      };
      let pointer = seat.get_pointer(&self.handle, ());
      self.cursor = self
        .shapes
        .as_ref()
        .map(|shapes| shapes.get_pointer(&pointer, &self.handle, ()));
      self.relative = self
        .relatives
        .as_ref()
        .map(|relatives| relatives.get_relative_pointer(&pointer, &self.handle, ()));
      self.pointer = Some(pointer);
      return;
    }
    self.release_pointer();
    self.state.inside = false;
    self.state.pointer.clear();
    self.hover_at = None;
    self.drag = None;
    self.model.update_hover(HoverTarget::None);
  }

  fn release_pointer(&mut self) {
    if let Some(cursor) = self.cursor.take() {
      cursor.destroy();
    }
    if let Some(relative) = self.relative.take() {
      relative.destroy();
    }
    if let Some(pointer) = self.pointer.take()
      && pointer.version() >= 3
    {
      pointer.release();
    }
  }

  /// Follows the pointer over the toolbar: hover, presses and the grip's drag.
  fn handle_pointer(&mut self) {
    // A drag's last position this batch; used only if no relative motion came with it.
    let mut dragged_to = None;
    for event in std::mem::take(&mut self.state.pointer) {
      match event {
        Pointer::Enter { serial, at } => {
          self.enter_serial = serial;
          self.hover(at);
        },
        Pointer::Motion { at } => {
          if self.drag.is_some() {
            dragged_to = Some(at);
          } else {
            self.hover(at);
          }
        },
        Pointer::Moved { by } => {
          if let Some(drag) = self.drag
            && by != (0.0, 0.0)
          {
            // The cursor stays on the output, so its place does too.
            let pointer = (
              (drag.pointer.0 + by.0).clamp(0.0, f64::from(self.output_size.0)),
              (drag.pointer.1 + by.1).clamp(0.0, f64::from(self.output_size.1)),
            );
            self.drag_to(Drag {
              pointer,
              relative: true,
              ..drag
            });
          }
        },
        Pointer::Leave => {
          self.hover_at = None;
          if self.drag.is_none() {
            self.model.update_hover(HoverTarget::None);
          }
        },
        Pointer::Press => self.press(),
        Pointer::Release => {
          if let Some(at) = dragged_to.take() {
            self.drag_absolute(at);
          }
          if self.drag.take().is_some() {
            self.set_cursor();
          }
        },
      }
    }
    if let Some(at) = dragged_to {
      self.drag_absolute(at);
    }
  }

  /// Follows a drag by the pointer's position, for pointers that send no relative motion (KWin
  /// sends none for tablets and absolute pointers). KWin gives the position from where the
  /// toolbar is now.
  fn drag_absolute(&mut self, at: (f64, f64)) {
    let (Some(drag), Some(toolbar)) = (self.drag, &self.toolbar) else {
      return;
    };
    if drag.relative {
      return;
    }
    let pointer = (
      f64::from(toolbar.position.0) + at.0,
      f64::from(toolbar.position.1) + at.1,
    );
    self.drag_to(Drag { pointer, ..drag });
  }

  fn target_at(&self, at: (f64, f64)) -> HoverTarget {
    toolbar_hover(
      at.0.floor() as i32,
      at.1.floor() as i32,
      toolbar_layout(self.model.metrics, 0, 0),
    )
  }

  fn hover(&mut self, at: (f64, f64)) {
    self.hover_at = Some(at);
    let target = self.target_at(at);
    self.model.update_hover(target);
    self.set_cursor();
  }

  fn press(&mut self) {
    let (Some(at), Some(toolbar)) = (self.hover_at, &self.toolbar) else {
      return;
    };
    let target = self.target_at(at);
    if target == HoverTarget::Drag {
      let start = toolbar.position;
      let pointer = (f64::from(start.0) + at.0, f64::from(start.1) + at.1);
      self.drag = Some(Drag {
        pressed: pointer,
        pointer,
        start,
        relative: false,
      });
      self.set_cursor();
      return;
    }
    if matches!(
      target,
      HoverTarget::Pause | HoverTarget::Stop | HoverTarget::Microphone
    ) {
      self.model.pressed = Some((target, Instant::now()));
    }
    match self.model.click(&self.controls, target) {
      Click::Stop => tracing::info!("Recording stopped from its toolbar"),
      Click::Changed | Click::Nothing => {},
    }
  }

  /// Moves the toolbar with the pointer's new place.
  fn drag_to(&mut self, drag: Drag) {
    self.drag = Some(drag);
    let Some(toolbar) = &mut self.toolbar else {
      return;
    };
    let proposed = (
      drag.start.0 + (drag.pointer.0 - drag.pressed.0).round() as i32,
      drag.start.1 + (drag.pointer.1 - drag.pressed.1).round() as i32,
    );
    let size = (self.model.metrics.width, self.model.metrics.height);
    if let Some(position) = drag_target(proposed, size, self.output_size, self.avoid)
      && position != toolbar.position
    {
      toolbar.position = position;
      toolbar.layer.layer.set_margin(position.1, 0, 0, position.0);
      toolbar.layer.surface.commit();
    }
  }

  /// The arrow, or the hand over the grip, closed while dragging.
  fn set_cursor(&self) {
    use wp_cursor_shape_device_v1::Shape;
    let Some(cursor) = &self.cursor else {
      return;
    };
    let shape = if self.drag.is_some() {
      Shape::Grabbing
    } else if self.model.hover == HoverTarget::Drag {
      Shape::Grab
    } else {
      Shape::Default
    };
    cursor.set_shape(self.enter_serial, shape);
  }

  /// Follows the recording until it stops, then takes the surfaces down.
  fn run(mut self) {
    loop {
      let controls = &self.controls;
      if controls.stop_requested() || controls.pause_failed.load(Ordering::SeqCst) {
        break;
      }
      if self.state.closed {
        tracing::warn!("The desktop closed the recording border");
        break;
      }
      self.model.sync_controls(&self.controls);
      if let Err(error) = self.paint_toolbar() {
        tracing::warn!(%error, "Cannot paint the recording toolbar");
      }
      let tick = if self.model.motion.active()
        || self.model.pressed_target(Instant::now()) != HoverTarget::None
      {
        MOTION_TICK
      } else {
        IDLE_TICK
      };
      if let Err(error) = self.wait(tick) {
        tracing::warn!(%error, "Recording border lost its Wayland connection");
        break;
      }
      self.sync_pointer();
      self.handle_pointer();
    }
    if let Some(toolbar) = self.toolbar.take() {
      toolbar.layer.destroy();
      for frame in toolbar.frames {
        frame.buffer.destroy();
      }
    }
    if let Some(border) = self.border.take() {
      border.destroy();
    }
    self.release_pointer();
    if let Err(error) = self.connection.flush() {
      tracing::debug!(%error, "Cannot take the recording border down cleanly");
    }
  }

  /// Handles what arrives within `timeout`.
  fn wait(&mut self, timeout: Duration) -> Result<()> {
    self.queue.flush()?;
    if let Some(guard) = self.queue.prepare_read() {
      let fd = guard.connection_fd();
      let mut fds = [rustix::event::PollFd::new(
        &fd,
        rustix::event::PollFlags::IN,
      )];
      let timeout = rustix::event::Timespec {
        tv_sec: timeout.as_secs() as i64,
        tv_nsec: i64::from(timeout.subsec_nanos()),
      };
      match rustix::event::poll(&mut fds, Some(&timeout)) {
        Ok(0) => drop(guard),
        Ok(_) => {
          guard.read()?;
        },
        Err(rustix::io::Errno::INTR) => drop(guard),
        Err(error) => return Err(error.into()),
      }
    }
    self.queue.dispatch_pending(&mut self.state)?;
    Ok(())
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

impl Dispatch<wl_output::WlOutput, usize> for State {
  fn event(
    state: &mut Self,
    _: &wl_output::WlOutput,
    event: wl_output::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    let Some(output) = state.outputs.get_mut(*index) else {
      return;
    };
    match event {
      wl_output::Event::Name { name } => output.0 = Some(name),
      wl_output::Event::Scale { factor } => output.1 = factor,
      _ => {},
    }
  }
}

impl Dispatch<ZwlrLayerSurfaceV1, usize> for State {
  fn event(
    state: &mut Self,
    layer: &ZwlrLayerSurfaceV1,
    event: zwlr_layer_surface_v1::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    match event {
      zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
        layer.ack_configure(serial);
        if let Some(configures) = state.configures.get_mut(*index) {
          *configures += 1;
        }
      },
      zwlr_layer_surface_v1::Event::Closed => state.closed = true,
      _ => {},
    }
  }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for State {
  fn event(
    state: &mut Self,
    _: &wl_buffer::WlBuffer,
    event: wl_buffer::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let wl_buffer::Event::Release = event
      && let Some(busy) = state.busy.get_mut(*index)
    {
      *busy = false;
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
    match event {
      wl_pointer::Event::Enter {
        serial,
        surface,
        surface_x,
        surface_y,
      } => {
        state.inside = state.toolbar.as_ref() == Some(&surface.id());
        if state.inside {
          state.pointer.push(Pointer::Enter {
            serial,
            at: (surface_x, surface_y),
          });
        }
      },
      wl_pointer::Event::Leave { .. } => {
        if std::mem::take(&mut state.inside) {
          state.pointer.push(Pointer::Leave);
        }
      },
      wl_pointer::Event::Motion {
        surface_x,
        surface_y,
        ..
      } if state.inside => state.pointer.push(Pointer::Motion {
        at: (surface_x, surface_y),
      }),
      wl_pointer::Event::Button {
        button,
        state: WEnum::Value(pressed),
        ..
      } if state.inside && button == BUTTON_LEFT => state.pointer.push(match pressed {
        wl_pointer::ButtonState::Pressed => Pointer::Press,
        _ => Pointer::Release,
      }),
      _ => {},
    }
  }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
impl Dispatch<ZwpRelativePointerV1, ()> for State {
  fn event(
    state: &mut Self,
    _: &ZwpRelativePointerV1,
    event: zwp_relative_pointer_v1::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event
      && state.inside
    {
      state.pointer.push(Pointer::Moved { by: (dx, dy) });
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
    }
  }
}
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore WpCursorShapeManagerV1);
delegate_noop!(State: ignore ZwpRelativePointerManagerV1);
delegate_noop!(State: ignore WpCursorShapeDeviceV1);

#[cfg(test)]
mod tests {
  use super::*;

  fn monitor(x: i32, y: i32, width: u32, height: u32, scale: f64) -> MonitorInfo {
    MonitorInfo {
      id: String::new(),
      name: String::new(),
      x,
      y,
      width,
      height,
      is_primary: false,
      dpi_scale: scale,
      logical_x: (f64::from(x) / scale) as i32,
      logical_y: (f64::from(y) / scale) as i32,
      logical_width: (f64::from(width) / scale) as u32,
      logical_height: (f64::from(height) / scale) as u32,
    }
  }

  #[test]
  fn the_area_lands_on_its_output_in_that_output_s_logical_pixels() {
    let monitors = vec![
      (Some("left".to_string()), monitor(0, 0, 1920, 1080, 1.0)),
      (Some("right".to_string()), monitor(1920, 0, 3840, 2160, 2.0)),
    ];
    let placed = placement((2020.0, 101.0, 2421.0, 300.0), &monitors).unwrap();
    assert_eq!(placed.output, "right");
    assert_eq!(placed.size, (1920, 1080));
    assert_eq!(placed.origin, (1920, 0));
    // 100..501 physical is 50..250.5 logical: rounded outward.
    assert_eq!(
      placed.region,
      RECT {
        left: 50,
        top: 50,
        right: 251,
        bottom: 150,
      }
    );
    assert!(placement((-50.0, -50.0, -10.0, -10.0), &monitors).is_err());
  }

  #[test]
  fn a_dragged_toolbar_stays_on_its_output_and_off_the_recording() {
    let avoid = RECT {
      left: 100,
      top: 100,
      right: 300,
      bottom: 200,
    };
    let size = (120, 38);
    let output = (1024, 768);
    assert_eq!(
      drag_target((400, 300), size, output, avoid),
      Some((400, 300))
    );
    // Off the output: kept at its edge.
    assert_eq!(
      drag_target((-50, 900), size, output, avoid),
      Some((0, 768 - 38))
    );
    // Onto the recorded area: refused, so it stays where it was.
    assert_eq!(drag_target((150, 150), size, output, avoid), None);
    assert_eq!(drag_target((299, 199), size, output, avoid), None);
    assert_eq!(
      drag_target((300, 200), size, output, avoid),
      Some((300, 200))
    );
  }

  #[test]
  fn the_border_stays_outside_the_area_and_on_the_output() {
    let region = RECT {
      left: 100,
      top: 100,
      right: 300,
      bottom: 200,
    };
    let (outer, shown) = border_bounds(region, (1920, 1080)).unwrap();
    assert_eq!(outer, shown);
    assert_eq!(outer.left, region.left - GAP - MARK);
    let mut pixels =
      vec![0u8; ((shown.right - shown.left) * (shown.bottom - shown.top) * 4) as usize];
    let stride = ((shown.right - shown.left) * 4) as usize;
    paint_border(&mut pixels, stride, outer, shown, 1);
    // Nothing is painted over the recorded area.
    for y in region.top..region.bottom {
      for x in region.left..region.right {
        let at = ((y - shown.top) as usize) * stride + ((x - shown.left) as usize) * 4;
        assert_eq!(pixels[at + 3], 0, "painted inside at {x},{y}");
      }
    }
    // An area filling the output leaves no room for a border.
    let whole = RECT {
      left: 0,
      top: 0,
      right: 1920,
      bottom: 1080,
    };
    assert!(border_bounds(whole, (1920, 1080)).is_none());
    // The GIF front-end tells this expected case from a real failure.
    assert!(anyhow::Error::from(FillsOutput).is::<FillsOutput>());
    // One at the output's edge keeps its other sides.
    let (outer, shown) = border_bounds(
      RECT {
        right: 400,
        ..whole
      },
      (1920, 1080),
    )
    .unwrap();
    assert_eq!(shown.left, 0);
    assert_eq!(outer.right, 400 + GAP + MARK);
  }
}
