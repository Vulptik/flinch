//! Screen capture from an X11 display, for desktops without a Wayland compositor (and so without
//! the ScreenCast portal): the recorded area of the root window, which holds every monitor, read at
//! the recording's frame rate on its own thread, with the pointer drawn in from XFixes when the
//! recording shows it. An area may cross monitors; what no monitor shows is black. The same thread
//! samples the mouse for click highlights, so the marks match the pointer in the frame. X11 lets any client read the screen, so nothing is asked of the user. The
//! newest frame is kept for the session loop as the PipeWire source keeps its own (`latest`).
//!
//! Only the 32-bit little-endian BGRx layout every current X server uses at depth 24 is read;
//! another layout is refused at Prepare rather than converted.
use crate::software::clicks::{ClickLayer, Sample};
use crate::software::{
  frames::{Frames, qpc},
  latest::{Reader, Shared},
};
use crate::{
  EngineError, ErrorKind, Result,
  recorder::{Acquisition, CaptureSource, PointerShape},
  types::{Region, SessionSpec},
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, KeyButMask, Window};
use x11rb::rust_connection::RustConnection;

/// The stage X11 capture errors name.
const STAGE: &str = "X11 capture";
/// XFixes 2 gives the cursor image with its position.
const XFIXES_VERSION: (u32, u32) = (2, 0);
/// XInput 2.1 reports presses to every client that asks, even while another app holds the pointer.
const XINPUT_VERSION: (u16, u16) = (2, 1);
/// The dots per inch at which X11 desktops show their interface at 100%.
const BASE_DPI: f64 = 96.0;
/// Larger areas are refused rather than copied (8K BGRA is 127 MiB), as the PipeWire source does.
const MAX_FRAME_BYTES: usize = 160 * 1024 * 1024;

fn capability(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::Capability, STAGE, reason)
}

fn lost(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::DeviceLost, STAGE, reason)
}

/// A rectangle on the X screen: `x,y,WIDTHxHEIGHT`, as Flinch names monitors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Area {
  pub(crate) x: i16,
  pub(crate) y: i16,
  pub(crate) width: u16,
  pub(crate) height: u16,
}

impl Area {
  pub(crate) fn parse(text: &str) -> Option<Self> {
    let mut parts = text.splitn(3, ',');
    let x = parts.next()?.parse().ok()?;
    let y = parts.next()?.parse().ok()?;
    let (width, height) = parts.next()?.split_once('x')?;
    let (width, height) = (width.parse().ok()?, height.parse().ok()?);
    (width > 0 && height > 0).then_some(Self {
      x,
      y,
      width,
      height,
    })
  }

  fn size(self) -> (u32, u32) {
    (u32::from(self.width), u32::from(self.height))
  }

  /// Whether the area lies on a `width` x `height` X screen.
  fn on_screen(self, width: u16, height: u16) -> bool {
    self.x >= 0
      && self.y >= 0
      && i32::from(self.x) + i32::from(self.width) <= i32::from(width)
      && i32::from(self.y) + i32::from(self.height) <= i32::from(height)
  }
}

/// A rectangle inside the recorded picture, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hole {
  x: usize,
  y: usize,
  width: usize,
  height: usize,
}

/// What one recording reads: the area on the X screen, and the parts of it no monitor shows.
#[derive(Debug, PartialEq, Eq)]
struct Recorded {
  area: Area,
  holes: Vec<Hole>,
}

/// The area `region` picks from `monitors`, relative to their bounding box, or all of that box.
fn recorded(monitors: &[Area], region: Option<Region>) -> Result<Recorded> {
  let edges = |area: &Area| {
    let (x, y) = (i32::from(area.x), i32::from(area.y));
    (x, y, x + i32::from(area.width), y + i32::from(area.height))
  };
  let (left, top, right, bottom) = monitors
    .iter()
    .map(edges)
    .reduce(|(l, t, r, b), (x, y, mr, mb)| (l.min(x), t.min(y), r.max(mr), b.max(mb)))
    .ok_or_else(|| EngineError::protocol("No X11 monitor to record"))?;
  let (x, y, width, height) = match region {
    Some(region) => {
      region.within((right - left) as u32, (bottom - top) as u32)?;
      (
        i64::from(left) + i64::from(region.x),
        i64::from(top) + i64::from(region.y),
        i64::from(region.width),
        i64::from(region.height),
      )
    },
    None => (
      left.into(),
      top.into(),
      (right - left).into(),
      (bottom - top).into(),
    ),
  };
  let outside = |_| capability("The recorded area is outside what X11 can address");
  let area = Area {
    x: x.try_into().map_err(outside)?,
    y: y.try_into().map_err(outside)?,
    width: width.try_into().map_err(outside)?,
    height: height.try_into().map_err(outside)?,
  };
  // Every monitor's part of the area, relative to it.
  let (left, top, right, bottom) = edges(&area);
  let shown: Vec<[usize; 4]> = monitors
    .iter()
    .map(edges)
    .map(|(l, t, r, b)| {
      [
        l.clamp(left, right) - left,
        t.clamp(top, bottom) - top,
        r.clamp(left, right) - left,
        b.clamp(top, bottom) - top,
      ]
      .map(|edge| edge as usize)
    })
    .filter(|[l, t, r, b]| r > l && b > t)
    .collect();
  Ok(Recorded {
    area,
    holes: holes(usize::from(area.width), usize::from(area.height), &shown),
  })
}

/// The parts of a `width` x `height` picture that none of `shown` (left, top, right, bottom)
/// covers.
fn holes(width: usize, height: usize, shown: &[[usize; 4]]) -> Vec<Hole> {
  let mut rows: Vec<usize> = shown
    .iter()
    .flat_map(|[_, top, _, bottom]| [*top, *bottom])
    .chain([0, height])
    .collect();
  rows.sort_unstable();
  rows.dedup();
  let mut holes = Vec::new();
  // Between two neighbouring edges every row is covered alike.
  for band in rows.windows(2) {
    let (y, end) = (band[0], band[1]);
    let mut covered: Vec<(usize, usize)> = shown
      .iter()
      .filter(|[_, top, _, bottom]| *top <= y && *bottom >= end)
      .map(|[left, _, right, _]| (*left, *right))
      .collect();
    covered.sort_unstable();
    let mut x = 0;
    for (left, right) in covered.into_iter().chain([(width, width)]) {
      if left > x {
        holes.push(Hole {
          x,
          y,
          width: left - x,
          height: end - y,
        });
      }
      x = x.max(right);
    }
  }
  holes
}

/// Blacks out `holes` in BGRx `pixels`, `width` pixels a row: the X server keeps old pixels, or
/// whatever a window has there, where no monitor shows them.
fn blacken(pixels: &mut [u8], width: usize, holes: &[Hole]) {
  for hole in holes {
    for y in hole.y..hole.y + hole.height {
      let start = (y * width + hole.x) * 4;
      if let Some(row) = pixels.get_mut(start..start + hole.width * 4) {
        row.fill(0);
      }
    }
  }
}

/// The X screen the worker was told to record.
pub(crate) struct Screen {
  /// The recorded monitor, or the first of several.
  monitor: Area,
  /// The mouse as the capture thread last saw it.
  mouse: Mouse,
}

impl Screen {
  /// From the worker's argument, the monitor's identity.
  pub(crate) fn parse(monitor: &str) -> Option<Self> {
    Some(Self {
      monitor: Area::parse(monitor)?,
      mouse: Mouse::default(),
    })
  }

  /// Click highlights from the mouse the capture thread samples with each frame.
  pub(crate) fn click_layer(&self) -> ClickLayer {
    let mouse = self.mouse.clone();
    ClickLayer::new((0.0, 0.0), 1.0, interface_scale(), move || *mouse.lock())
  }

  /// What `spec` records of this screen: its region over the monitor and any it spans.
  fn recorded(&self, spec: &SessionSpec) -> Result<Recorded> {
    let mut monitors = vec![self.monitor];
    for monitor in &spec.span {
      monitors.push(
        Area::parse(monitor).ok_or_else(|| EngineError::protocol("Invalid X11 monitor area"))?,
      );
    }
    recorded(&monitors, spec.region)
  }
}

/// The desktop's interface scale, from the `Xft.dpi` X11 desktops publish; 1 where none is set.
fn interface_scale() -> f64 {
  let dpi = x11rb::connect(None)
    .map_err(|error| error.to_string())
    .and_then(|(connection, _)| {
      x11rb::resource_manager::new_from_default(&connection).map_err(|error| error.to_string())
    })
    .map(|resources| resources.get_value::<f64>("Xft.dpi", "").ok().flatten());
  match dpi {
    Ok(dpi) => dpi.map_or(1.0, |dpi| dpi / BASE_DPI),
    Err(error) => {
      eprintln!("X11 capture: no interface scale ({error}); click highlights are drawn at 100%");
      1.0
    },
  }
}

/// The newest mouse sample, its pointer relative to the recorded area.
#[derive(Clone)]
struct Mouse(Arc<Mutex<Sample>>);

impl Default for Mouse {
  fn default() -> Self {
    Self(Arc::new(Mutex::new(Sample {
      down: [false; 2],
      presses: [0; 2],
      pointer: (0.0, 0.0),
    })))
  }
}

impl Mouse {
  fn lock(&self) -> MutexGuard<'_, Sample> {
    self.0.lock().unwrap_or_else(|error| error.into_inner())
  }

  /// One frame's sample: the buttons down now, the presses reported since the last frame (left,
  /// right) and the pointer. A press the buttons show is counted once, as the button they show:
  /// reported presses are of the device's own buttons, which a left-handed setup may swap. The
  /// report alone counts a click pressed and released between two frames.
  fn sample(&self, down: [bool; 2], reported: [u32; 2], pointer: (f64, f64)) {
    let mut sample = self.lock();
    let risen = [down[0] && !sample.down[0], down[1] && !sample.down[1]];
    let pressed = if risen == [false; 2] {
      reported
    } else {
      risen.map(u32::from)
    };
    for (count, pressed) in sample.presses.iter_mut().zip(pressed) {
      *count = count.wrapping_add(pressed);
    }
    sample.down = down;
    sample.pointer = pointer;
  }
}

/// Reads the mouse for click highlights.
struct Buttons {
  mouse: Mouse,
  /// What the X display maps each device button to: 1 is the left button, 3 the right.
  map: Vec<u8>,
}

impl Buttons {
  /// Asks for every press on the display. Without XInput 2 a click shorter than a frame is
  /// missed, and the log says so.
  fn open(connection: &RustConnection, root: Window, mouse: Mouse) -> Self {
    if let Err(error) = select_presses(connection, root) {
      eprintln!("X11 capture: {error}; very short clicks are not highlighted");
    }
    let map = connection
      .get_pointer_mapping()
      .ok()
      .and_then(|cookie| cookie.reply().ok())
      .map(|reply| reply.map)
      .unwrap_or_default();
    Self { mouse, map }
  }

  /// Which highlight a device button's press gets: 0 left, 1 right.
  fn side(&self, button: u32) -> Option<usize> {
    let index = usize::try_from(button).ok()?.checked_sub(1)?;
    match self
      .map
      .get(index)
      .map_or(button, |mapped| (*mapped).into())
    {
      1 => Some(0),
      3 => Some(1),
      _ => None,
    }
  }

  /// Samples the mouse over `area`. A display that does not answer leaves the last sample; the
  /// next frame's read then fails with the cause.
  fn sample(&self, connection: &RustConnection, root: Window, area: Area) {
    let Some(pointer) = connection
      .query_pointer(root)
      .ok()
      .and_then(|cookie| cookie.reply().ok())
    else {
      return;
    };
    // Presses reported before the reply are already queued.
    let mut reported = [0u32; 2];
    while let Ok(Some(event)) = connection.poll_for_event() {
      if let Event::XinputRawButtonPress(press) = event
        && let Some(side) = self.side(press.detail)
      {
        reported[side] = reported[side].saturating_add(1);
      }
    }
    self.mouse.sample(
      [
        pointer.mask.contains(KeyButMask::BUTTON1),
        pointer.mask.contains(KeyButMask::BUTTON3),
      ],
      reported,
      (
        f64::from(pointer.root_x) - f64::from(area.x),
        f64::from(pointer.root_y) - f64::from(area.y),
      ),
    );
  }
}

/// Has the display report every button press to this connection.
fn select_presses(
  connection: &RustConnection,
  root: Window,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
  let version = connection
    .xinput_xi_query_version(XINPUT_VERSION.0, XINPUT_VERSION.1)?
    .reply()?;
  if (version.major_version, version.minor_version) < XINPUT_VERSION {
    return Err(
      format!(
        "XInput {}.{} does not report presses",
        version.major_version, version.minor_version
      )
      .into(),
    );
  }
  connection
    .xinput_xi_select_events(
      root,
      &[xinput::EventMask {
        deviceid: xinput::Device::ALL_MASTER.into(),
        mask: vec![xinput::XIEventMask::RAW_BUTTON_PRESS],
      }],
    )?
    .check()?;
  Ok(())
}

/// The pointer as XFixes gives it: premultiplied ARGB pixels and its top-left on the screen.
pub(crate) struct Pointer {
  pub(crate) left: i32,
  pub(crate) top: i32,
  pub(crate) width: usize,
  pub(crate) height: usize,
  pub(crate) argb: Vec<u32>,
}

/// One connection, ready to read the area.
struct Grabber {
  connection: RustConnection,
  root: Window,
  area: Area,
  holes: Vec<Hole>,
  cursor: bool,
  /// For click highlights.
  buttons: Option<Buttons>,
}

impl Grabber {
  /// `clicks` receives the mouse with every frame when the recording highlights clicks.
  fn open(recorded: Recorded, cursor: bool, clicks: Option<Mouse>) -> Result<Self> {
    let Recorded { area, holes } = recorded;
    let (connection, number) = x11rb::connect(None)
      .map_err(|error| capability(format!("Cannot connect to the X display: {error}")))?;
    let setup = connection.setup();
    let screen = setup
      .roots
      .get(number)
      .ok_or_else(|| capability(format!("The X display has no screen {number}")))?;
    let format = setup
      .pixmap_formats
      .iter()
      .find(|format| format.depth == screen.root_depth);
    let visual = screen
      .allowed_depths
      .iter()
      .flat_map(|depth| &depth.visuals)
      .find(|visual| visual.visual_id == screen.root_visual);
    let layout = (
      format.map(|format| format.bits_per_pixel),
      setup.image_byte_order,
      visual.map(|visual| (visual.red_mask, visual.green_mask, visual.blue_mask)),
    );
    if layout
      != (
        Some(32),
        ImageOrder::LSB_FIRST,
        Some((0x00ff_0000, 0x0000_ff00, 0x0000_00ff)),
      )
    {
      return Err(capability(format!(
        "The X display's pixel layout {layout:?} is not BGRx"
      )));
    }
    if !area.on_screen(screen.width_in_pixels, screen.height_in_pixels) {
      return Err(capability(format!(
        "The recorded area {area:?} is not on the {}x{} X screen",
        screen.width_in_pixels, screen.height_in_pixels
      )));
    }
    let root = screen.root;
    if usize::from(area.width) * usize::from(area.height) * 4 > MAX_FRAME_BYTES {
      return Err(capability(format!(
        "The recorded area {area:?} is too large"
      )));
    }
    let cursor = cursor && xfixes(&connection);
    let buttons = clicks.map(|mouse| Buttons::open(&connection, root, mouse));
    Ok(Self {
      connection,
      root,
      area,
      holes,
      cursor,
      buttons,
    })
  }

  /// The area's pixels, BGRx rows of `width * 4` bytes, with the pointer drawn in. Samples the
  /// mouse for click highlights with it.
  fn grab(&self) -> Result<Vec<u8>> {
    let reply = self
      .connection
      .get_image(
        ImageFormat::Z_PIXMAP,
        self.root,
        self.area.x,
        self.area.y,
        self.area.width,
        self.area.height,
        u32::MAX,
      )
      .map_err(|error| lost(format!("Cannot ask the X display for the screen: {error}")))?
      .reply()
      .map_err(|error| lost(format!("The X display did not return the screen: {error}")))?;
    let (width, height) = (usize::from(self.area.width), usize::from(self.area.height));
    let mut pixels = reply.data;
    if pixels.len() != width * height * 4 {
      return Err(lost(format!(
        "The X screen image is {} bytes, {} expected",
        pixels.len(),
        width * height * 4
      )));
    }
    blacken(&mut pixels, width, &self.holes);
    if let Some(buttons) = &self.buttons {
      buttons.sample(&self.connection, self.root, self.area);
    }
    if self.cursor
      && let Some(pointer) = self.pointer()
    {
      draw_pointer(&mut pixels, width, height, &pointer);
    }
    Ok(pixels)
  }

  /// The pointer relative to the area, or `None` when XFixes cannot say (it is then left out of
  /// this frame only).
  fn pointer(&self) -> Option<Pointer> {
    let image = self
      .connection
      .xfixes_get_cursor_image()
      .ok()?
      .reply()
      .ok()?;
    Some(Pointer {
      left: i32::from(image.x) - i32::from(image.xhot) - i32::from(self.area.x),
      top: i32::from(image.y) - i32::from(image.yhot) - i32::from(self.area.y),
      width: usize::from(image.width),
      height: usize::from(image.height),
      argb: image.cursor_image,
    })
  }
}

/// Whether XFixes can give the pointer's image; without it recordings have no pointer, and the
/// log says why.
fn xfixes(connection: &RustConnection) -> bool {
  match connection
    .xfixes_query_version(XFIXES_VERSION.0, XFIXES_VERSION.1)
    .map_err(|error| error.to_string())
    .and_then(|cookie| cookie.reply().map_err(|error| error.to_string()))
  {
    Ok(version) if (version.major_version, version.minor_version) >= XFIXES_VERSION => true,
    Ok(version) => {
      eprintln!(
        "X11 capture: XFixes {}.{} has no cursor image; recording without the pointer",
        version.major_version, version.minor_version
      );
      false
    },
    Err(error) => {
      eprintln!("X11 capture: XFixes is missing ({error}); recording without the pointer");
      false
    },
  }
}

/// Blends the premultiplied ARGB pointer over BGRx `pixels` (`width` x `height`), clipped.
pub(crate) fn draw_pointer(pixels: &mut [u8], width: usize, height: usize, pointer: &Pointer) {
  if pointer.argb.len() < pointer.width * pointer.height {
    return;
  }
  for row in 0..pointer.height {
    let Some(y) = usize::try_from(pointer.top + row as i32)
      .ok()
      .filter(|y| *y < height)
    else {
      continue;
    };
    for column in 0..pointer.width {
      let Some(x) = usize::try_from(pointer.left + column as i32)
        .ok()
        .filter(|x| *x < width)
      else {
        continue;
      };
      let argb = pointer.argb[row * pointer.width + column];
      let alpha = argb >> 24;
      if alpha == 0 {
        continue;
      }
      let target = (y * width + x) * 4;
      let Some(pixel) = pixels.get_mut(target..target + 3) else {
        continue;
      };
      // BGR order in memory; the pointer's channels are already multiplied by its alpha.
      for (channel, shift) in pixel.iter_mut().zip([0u32, 8, 16]) {
        let source = (argb >> shift) & 0xff;
        let below = u32::from(*channel) * (255 - alpha) / 255;
        *channel = (source + below).min(255) as u8;
      }
    }
  }
}

pub(crate) struct X11Grab {
  reader: Reader,
  quit: Arc<AtomicBool>,
  thread: Option<JoinHandle<()>>,
}

impl X11Grab {
  /// Opens the display, reads the area `spec` records once (so a display that cannot be read fails
  /// Prepare), then keeps reading it every `1 / fps` on its own thread. Returns the source and the
  /// area's size.
  pub(crate) fn connect(screen: &Screen, spec: &SessionSpec) -> Result<(Self, (u32, u32))> {
    let recorded = screen.recorded(spec)?;
    let area = recorded.area;
    let clicks = spec.clicks.then(|| screen.mouse.clone());
    let grabber = Grabber::open(recorded, spec.cursor, clicks)?;
    let shared = Arc::new(Shared::new(STAGE));
    publish(&shared, grabber.grab()?, area.size());
    let period = Duration::from_secs(1) / spec.fps.max(1);
    let quit = Arc::new(AtomicBool::new(false));
    let (owner, stopping) = (shared.clone(), quit.clone());
    let thread = std::thread::Builder::new()
      .name("X11 capture".into())
      .spawn(move || run(&grabber, period, &owner, &stopping))
      .map_err(|e| EngineError::io("X11 capture thread", e))?;
    Ok((
      Self {
        reader: Reader::new(shared),
        quit,
        thread: Some(thread),
      },
      area.size(),
    ))
  }

  /// Ends the capture thread and waits for it; it notices within one frame period.
  fn close(&mut self) {
    self.quit.store(true, Ordering::Release);
    if let Some(thread) = self.thread.take()
      && thread.join().is_err()
    {
      self
        .reader
        .shared
        .fail(lost("The X11 capture thread panicked"));
    }
  }
}

impl Drop for X11Grab {
  fn drop(&mut self) {
    self.close();
  }
}

/// Makes `pixels` the newest frame, dated now on the session clock.
fn publish(shared: &Shared, mut pixels: Vec<u8>, (width, height): (u32, u32)) {
  let pts = qpc().ok();
  let mut latest = shared.lock();
  std::mem::swap(&mut latest.pixels, &mut pixels);
  latest.size = Some((width, height));
  latest.stride = width as usize * 4;
  latest.width = width;
  latest.height = height;
  latest.pts = pts;
  latest.sequence += 1;
}

/// The capture thread: one frame per period, without catching up on late ones. A failed read ends
/// the recording's source with its cause.
fn run(grabber: &Grabber, period: Duration, shared: &Shared, quit: &AtomicBool) {
  let mut next = Instant::now() + period;
  while !quit.load(Ordering::Acquire) {
    let now = Instant::now();
    if now < next {
      std::thread::sleep((next - now).min(period));
      continue;
    }
    next = (next + period).max(now);
    match grabber.grab() {
      Ok(pixels) => publish(shared, pixels, grabber.area.size()),
      Err(error) => {
        shared.fail(error);
        return;
      },
    }
  }
}

impl CaptureSource<Frames> for X11Grab {
  fn start(&self) -> Result<()> {
    Ok(())
  }
  fn stop(&mut self) -> Result<()> {
    self.close();
    self.reader.invalidate();
    Ok(())
  }
  fn acquire(&mut self, gpu: &Frames) -> Result<Acquisition> {
    let running = self.thread.is_some();
    self.reader.acquire(gpu, running)
  }
  fn valid(&self) -> bool {
    self.reader.valid()
  }
  fn pointer(&self) -> &PointerShape {
    self.reader.pointer()
  }
  fn pointer_mut(&mut self) -> &mut PointerShape {
    self.reader.pointer_mut()
  }
  fn synthetic_index(&mut self, _: u64) {}
  fn take_presents(&mut self) -> u32 {
    self.reader.take_presents()
  }
  fn take_pointer_failures(&mut self) -> Vec<EngineError> {
    Vec::new()
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
  use super::*;

  #[test]
  fn the_area_is_the_monitors_identity() {
    assert_eq!(
      Area::parse("1366,0,1920x1080"),
      Some(Area {
        x: 1366,
        y: 0,
        width: 1920,
        height: 1080
      })
    );
    for text in [
      "0,0,0x768",
      "0,0,1366",
      "0,1366x768",
      "a,0,1x1",
      "0,0,1x1x1",
      "",
    ] {
      assert_eq!(Area::parse(text), None, "{text}");
    }
    let area = Area::parse("1366,0,1920x1080");
    assert!(area.is_some_and(|area| area.on_screen(3286, 1080)));
    assert!(area.is_some_and(|area| !area.on_screen(3000, 1080)));
    assert!(Area::parse("-1,0,10x10").is_some_and(|area| !area.on_screen(100, 100)));
  }

  /// 2x2 grey picture as BGRx.
  fn picture() -> Vec<u8> {
    [100u8, 100, 100, 0].repeat(4)
  }

  #[test]
  fn the_pointer_is_blended_and_clipped() {
    let mut pixels = picture();
    // An opaque green pixel and an opaque blue one, hanging off the picture's left edge by one.
    let pointer = Pointer {
      left: -1,
      top: 0,
      width: 2,
      height: 1,
      argb: vec![0xff00_ff00, 0xff00_00ff],
    };
    draw_pointer(&mut pixels, 2, 2, &pointer);
    // Column -1 is off the picture; column 0 gets the second pointer pixel (opaque blue).
    assert_eq!(&pixels[0..4], &[255, 0, 0, 0]);
    assert_eq!(&pixels[4..16], &picture()[4..16]);

    let mut pixels = picture();
    let half_white = Pointer {
      left: 1,
      top: 1,
      width: 1,
      height: 1,
      argb: vec![0x8080_8080],
    };
    draw_pointer(&mut pixels, 2, 2, &half_white);
    // 128 + 100 * 127 / 255 = 177 on each channel, alpha byte untouched.
    assert_eq!(&pixels[12..16], &[177, 177, 177, 0]);
    assert_eq!(&pixels[0..12], &picture()[0..12]);
  }

  #[test]
  fn a_short_pointer_image_draws_nothing() {
    let mut pixels = picture();
    let broken = Pointer {
      left: 0,
      top: 0,
      width: 2,
      height: 2,
      argb: vec![0xffff_ffff],
    };
    draw_pointer(&mut pixels, 2, 2, &broken);
    assert_eq!(pixels, picture());
  }

  fn area(text: &str) -> Area {
    Area::parse(text).expect("area")
  }

  fn region(x: u32, y: u32, width: u32, height: u32) -> Option<Region> {
    Some(Region {
      x,
      y,
      width,
      height,
    })
  }

  #[test]
  fn a_region_is_read_alone_where_it_sits_on_the_screen() {
    let right = [area("1366,0,1920x1080")];
    let picked = recorded(&right, region(100, 50, 640, 480)).expect("region");
    assert_eq!(picked.area, area("1466,50,640x480"));
    assert!(picked.holes.is_empty());
    assert_eq!(recorded(&right, None).expect("whole").area, right[0]);
    assert!(recorded(&right, region(1500, 0, 640, 480)).is_err());
  }

  #[test]
  fn an_area_across_monitors_is_one_picture_with_black_where_none_shows() {
    // 1366x768 beside a taller 1920x1080 that starts 100 pixels higher.
    let monitors = [area("0,100,1366x768"), area("1366,0,1920x1080")];
    let whole = recorded(&monitors, None).expect("whole");
    assert_eq!(whole.area, area("0,0,3286x1080"));
    let hole = |x, y, width, height| Hole {
      x,
      y,
      width,
      height,
    };
    assert_eq!(
      whole.holes,
      [hole(0, 0, 1366, 100), hole(0, 868, 1366, 212)]
    );
    // The order the monitors come in changes nothing.
    let swapped = [monitors[1], monitors[0]];
    assert_eq!(recorded(&swapped, None).expect("swapped"), whole);
    // A region over the seam, inside both, has no hole; one reaching above the left has.
    let seam = recorded(&monitors, region(1266, 200, 200, 300)).expect("seam");
    assert_eq!(seam.area, area("1266,200,200x300"));
    assert!(seam.holes.is_empty());
    let above = recorded(&monitors, region(1266, 40, 200, 100)).expect("above");
    assert_eq!(above.holes, [hole(0, 0, 100, 60)]);
  }

  #[test]
  fn monitors_apart_leave_the_space_between_them_black() {
    let monitors = [area("0,0,4x2"), area("6,0,4x2")];
    let recorded = recorded(&monitors, None).expect("apart");
    assert_eq!(
      recorded.holes,
      [Hole {
        x: 4,
        y: 0,
        width: 2,
        height: 2
      }]
    );
    let mut pixels = vec![9u8; 10 * 2 * 4];
    blacken(&mut pixels, 10, &recorded.holes);
    for (index, pixel) in pixels.chunks(4).enumerate() {
      let black = (4..6).contains(&(index % 10));
      assert_eq!(pixel, if black { [0; 4] } else { [9; 4] }, "{index}");
    }
  }

  #[test]
  fn each_press_counts_once_however_it_is_seen() {
    let mouse = Mouse::default();
    let presses = |down, reported| {
      mouse.sample(down, reported, (3.0, 4.0));
      mouse.lock().presses
    };
    // Pressed and still down: the buttons and the report are the same click.
    assert_eq!(presses([true, false], [1, 0]), [1, 0]);
    assert_eq!(presses([true, false], [0, 0]), [1, 0]);
    // Released and pressed again between two frames: only the report shows it.
    assert_eq!(presses([true, false], [1, 0]), [2, 0]);
    assert_eq!(presses([false, false], [0, 0]), [2, 0]);
    // A whole click between two frames.
    assert_eq!(presses([false, false], [0, 1]), [2, 1]);
    // Swapped buttons: the device reports its right one, the display shows the left down.
    assert_eq!(presses([true, false], [0, 1]), [3, 1]);
    assert_eq!(mouse.lock().pointer, (3.0, 4.0));
  }

  #[test]
  fn a_device_button_is_highlighted_as_the_display_maps_it() {
    let buttons = |map: &[u8]| Buttons {
      mouse: Mouse::default(),
      map: map.to_vec(),
    };
    let sides = |buttons: Buttons| [1, 2, 3, 4, 0].map(|button| buttons.side(button));
    assert_eq!(
      sides(buttons(&[1, 2, 3, 4])),
      [Some(0), None, Some(1), None, None]
    );
    assert_eq!(
      sides(buttons(&[3, 2, 1, 4])),
      [Some(1), None, Some(0), None, None]
    );
    // Unmapped: the usual numbers.
    assert_eq!(sides(buttons(&[])), [Some(0), None, Some(1), None, None]);
  }

  fn spec(output: std::path::PathBuf) -> SessionSpec {
    SessionSpec {
      capture: crate::types::CaptureKind::Auto,
      cursor: true,
      fps: 30,
      monitor: "0,0,64x48".into(),
      ..crate::software::session::tests::spec(output, None)
    }
  }

  /// Records the real X display for a moment. Run it in an X11 session or on Xvfb:
  /// `DISPLAY=:99 cargo test -p flinch-video-engine --lib linux::x11 -- --ignored`.
  #[test]
  #[ignore = "reads the real X display (X11 desktop session or Xvfb)"]
  fn the_x_screen_is_read_at_the_frame_rate() -> Result<()> {
    let screen = Screen::parse("0,0,64x48").expect("screen");
    let (mut grab, size) = X11Grab::connect(&screen, &spec("unused.mp4".into()))?;
    assert_eq!(size, (64, 48));
    std::thread::sleep(Duration::from_millis(500));
    let sequence = grab.reader.shared.lock().sequence;
    assert!(sequence >= 10, "{sequence} frames in half a second");
    grab.stop()?;
    Ok(())
  }

  /// Records two displays with a gap between them while the mouse clicks, on a display of at least
  /// 700x300 that nothing else uses (it moves the pointer and clicks): Xvfb. The recording is kept
  /// at `FLINCH_X11_SAMPLE` when set.
  #[test]
  #[ignore = "moves the pointer and clicks on the X display (Xvfb)"]
  fn clicks_across_two_displays_are_recorded() {
    use crate::recorder::{ClickOverlay, Picture};
    use crate::software::session::tests::record_from;
    use x11rb::protocol::xproto::{
      BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux, MOTION_NOTIFY_EVENT,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;

    let (connection, number) = x11rb::connect(None).expect("display");
    let root = connection.setup().roots[number].root;
    let gray = ChangeWindowAttributesAux::new().background_pixel(0x0080_8080);
    connection
      .change_window_attributes(root, &gray)
      .expect("gray");
    connection
      .clear_area(false, root, 0, 0, 0, 0)
      .expect("clear");
    let fake = move |kind: u8, detail: u8, x: i16, y: i16| {
      connection
        .xtest_fake_input(kind, detail, 0, root, x, y, 0)
        .expect("input")
        .check()
        .expect("accepted");
    };
    fake(MOTION_NOTIFY_EVENT, 0, 500, 150);

    let directory = tempfile::tempdir().expect("directory");
    let output = std::env::var_os("FLINCH_X11_SAMPLE")
      .map(std::path::PathBuf::from)
      .unwrap_or_else(|| directory.path().join("x11.mp4"));
    let spec = SessionSpec {
      monitor: "0,0,300x300".into(),
      span: vec!["400,0,300x300".into()],
      region: region(100, 50, 500, 200),
      clicks: true,
      ..spec(output)
    };
    let screen = Screen::parse(&spec.monitor).expect("screen");
    let mut layer = screen.click_layer();
    let (mut grab, size) = X11Grab::connect(&screen, &spec).expect("grab");
    assert_eq!(size, (500, 200));
    {
      let latest = grab.reader.shared.lock();
      let at = |x: usize| latest.pixels[(20 * 500 + x) * 4];
      assert_eq!([at(199), at(200), at(299), at(300)], [0x80, 0, 0, 0x80]);
    }
    assert!(!layer.tick(1));
    // Pressed and released faster than any frame, then held.
    fake(BUTTON_PRESS_EVENT, 1, 0, 0);
    fake(BUTTON_RELEASE_EVENT, 1, 0, 0);
    std::thread::sleep(Duration::from_millis(100));
    assert!(layer.tick(2), "the quick click is highlighted");
    assert_eq!(screen.mouse.lock().presses, [1, 0]);
    assert_eq!(screen.mouse.lock().pointer, (400.0, 100.0));
    fake(BUTTON_PRESS_EVENT, 3, 0, 0);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(screen.mouse.lock().down, [false, true]);
    fake(BUTTON_RELEASE_EVENT, 3, 0, 0);
    grab.stop().expect("stopped");

    let clicking = std::thread::spawn(move || {
      std::thread::sleep(Duration::from_millis(1000));
      fake(BUTTON_PRESS_EVENT, 1, 0, 0);
      std::thread::sleep(Duration::from_millis(600));
      fake(BUTTON_RELEASE_EVENT, 1, 0, 0);
    });
    let source = crate::software::session::Source::Stream(super::super::session::Opening::X11(
      Screen::parse(&spec.monitor).expect("screen"),
    ));
    let (session, _) = record_from(spec, source, 3);
    clicking.join().expect("clicks");
    assert_eq!((session.gpu.width(), session.gpu.height()), (500, 200));
    assert!(session.snapshot.frames_encoded >= 60);
  }
}
