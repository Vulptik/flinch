//! Screen capture from an X11 display, for desktops without a Wayland compositor (and so without
//! the ScreenCast portal): the recorded monitor's rectangle of the root window, read at the
//! recording's frame rate on its own thread, with the pointer drawn in from XFixes when the
//! recording shows it. X11 lets any client read the screen, so nothing is asked of the user. The
//! newest frame is kept for the session loop as the PipeWire source keeps its own (`latest`).
//!
//! Only the 32-bit little-endian BGRx layout every current X server uses at depth 24 is read;
//! another layout is refused at Prepare rather than converted.
use crate::software::{
  frames::{Frames, qpc},
  latest::{Reader, Shared},
};
use crate::{
  EngineError, ErrorKind, Result,
  recorder::{Acquisition, CaptureSource, PointerShape},
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

/// The stage X11 capture errors name.
const STAGE: &str = "X11 capture";
/// XFixes 2 gives the cursor image with its position.
const XFIXES_VERSION: (u32, u32) = (2, 0);
/// Larger areas are refused rather than copied (8K BGRA is 127 MiB), as the PipeWire source does.
const MAX_FRAME_BYTES: usize = 160 * 1024 * 1024;

fn capability(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::Capability, STAGE, reason)
}

fn lost(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::DeviceLost, STAGE, reason)
}

/// The recorded monitor's rectangle on the X screen: `x,y,WIDTHxHEIGHT`, as Flinch names monitors.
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
  cursor: bool,
}

impl Grabber {
  fn open(area: Area, cursor: bool) -> Result<Self> {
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
        "The monitor {area:?} is not on the {}x{} X screen",
        screen.width_in_pixels, screen.height_in_pixels
      )));
    }
    let root = screen.root;
    if usize::from(area.width) * usize::from(area.height) * 4 > MAX_FRAME_BYTES {
      return Err(capability(format!(
        "The monitor {area:?} is too large to record"
      )));
    }
    let cursor = cursor && xfixes(&connection);
    Ok(Self {
      connection,
      root,
      area,
      cursor,
    })
  }

  /// The area's pixels, BGRx rows of `width * 4` bytes, with the pointer drawn in.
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
  /// Opens the display, reads the area once (so a display that cannot be read fails Prepare), then
  /// keeps reading it every `1 / fps` on its own thread. Returns the source and the area's size.
  pub(crate) fn connect(area: Area, fps: u32, cursor: bool) -> Result<(Self, (u32, u32))> {
    let grabber = Grabber::open(area, cursor)?;
    let shared = Arc::new(Shared::new(STAGE));
    publish(&shared, grabber.grab()?, area.size());
    let period = Duration::from_secs(1) / fps.max(1);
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

  /// Records the real X display for a moment. Run it in an X11 session or on Xvfb:
  /// `DISPLAY=:99 cargo test -p flinch-video-engine --lib linux::x11 -- --ignored`.
  #[test]
  #[ignore = "reads the real X display (X11 desktop session or Xvfb)"]
  fn the_x_screen_is_read_at_the_frame_rate() -> Result<()> {
    let area = Area {
      x: 0,
      y: 0,
      width: 64,
      height: 48,
    };
    let (mut grab, size) = X11Grab::connect(area, 30, true)?;
    assert_eq!(size, (64, 48));
    std::thread::sleep(Duration::from_millis(500));
    let sequence = grab.reader.shared.lock().sequence;
    assert!(sequence >= 10, "{sequence} frames in half a second");
    grab.stop()?;
    Ok(())
  }
}
