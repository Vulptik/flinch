//! CPU pictures for the software pipeline: the BGRA desktop cache and NV12 surface pool converted
//! with the shared BGRA-to-NV12 path, the synthetic source, the pieces the software sessions do
//! not have yet, the poll timer and the monotonic clock.
use crate::{
  EngineError, ErrorKind, Result,
  gif::Nv12,
  metrics::timings::Timings,
  recorder::{
    Acquisition, CaptureSource, ClickOverlay, CursorLayer, DisplaySource, GpuClock, Media, Pacer,
    Picture, PointerShape,
  },
  thumbnail::{self, Thumbnail},
  types::*,
};
use std::{
  path::Path,
  sync::{Mutex, MutexGuard},
};

/// The session clock in 100 ns units: the clock the platform dates captured buffers with.
/// Linux: CLOCK_MONOTONIC (PipeWire). macOS: CLOCK_UPTIME_RAW, the host time of Core Media and
/// ScreenCaptureKit (mach_absolute_time), which stops while the Mac sleeps.
#[cfg(target_os = "linux")]
const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
#[cfg(target_os = "macos")]
const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;

pub(crate) fn qpc() -> Result<u64> {
  let mut now = libc::timespec {
    tv_sec: 0,
    tv_nsec: 0,
  };
  // SAFETY: a valid clock id and a writable timespec that is not retained.
  if unsafe { libc::clock_gettime(CLOCK, &mut now) } != 0 {
    return Err(EngineError::io(
      "monotonic clock",
      std::io::Error::last_os_error(),
    ));
  }
  let seconds = u64::try_from(now.tv_sec).map_err(|_| EngineError::protocol("Negative clock"))?;
  let nanos = u64::try_from(now.tv_nsec).map_err(|_| EngineError::protocol("Negative clock"))?;
  seconds
    .checked_mul(crate::time::SECOND)
    .and_then(|value| value.checked_add(nanos / 100))
    .ok_or_else(|| EngineError::protocol("Monotonic clock overflow"))
}

/// A picture buffer; the session loop works through shared references.
pub(crate) struct Plane(Mutex<Vec<u8>>);
impl Plane {
  fn new(bytes: usize) -> Self {
    Self(Mutex::new(vec![0; bytes]))
  }
  /// A plane holding `bytes`, for the VideoToolbox fixture.
  #[cfg(all(test, target_os = "macos"))]
  pub(crate) fn filled(bytes: Vec<u8>) -> Self {
    Self(Mutex::new(bytes))
  }
  /// No code panics while holding a plane, so a poisoned lock still holds a whole picture.
  pub(crate) fn lock(&self) -> MutexGuard<'_, Vec<u8>> {
    self
      .0
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }
}

/// The desktop cache (BGRA at the display's size) and the NV12 surface pool (the recorded area).
pub(crate) struct Frames {
  desktop: Plane,
  surfaces: Vec<Plane>,
  display: (u32, u32),
  region: Option<Region>,
  width: u32,
  height: u32,
  /// A frame with click marks drawn in, made the first time marks show.
  #[cfg(target_os = "macos")]
  scratch: std::sync::OnceLock<Plane>,
}
impl Frames {
  pub(crate) fn new(display: (u32, u32), region: Option<Region>, fps: u32) -> Result<Self> {
    let (width, height) = match region {
      Some(region) => {
        region.within(display.0, display.1)?;
        (region.width, region.height)
      },
      None => display,
    };
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) || width == 0 {
      return Err(EngineError::protocol(
        "NV12 needs an even, non-empty picture",
      ));
    }
    let desktop = (display.0 as usize)
      .checked_mul(display.1 as usize)
      .and_then(|pixels| pixels.checked_mul(4))
      .ok_or_else(|| EngineError::protocol("Desktop size overflow"))?;
    let surface = width as usize * height as usize * 3 / 2;
    Ok(Self {
      desktop: Plane::new(desktop),
      surfaces: (0..crate::limits::wanted_surfaces(fps))
        .map(|_| Plane::new(surface))
        .collect(),
      display,
      region,
      width,
      height,
      #[cfg(target_os = "macos")]
      scratch: std::sync::OnceLock::new(),
    })
  }
  /// `source` with `marks` drawn in, in the scratch plane, so the desktop cache keeps the
  /// screen's own pixels.
  #[cfg(target_os = "macos")]
  pub(crate) fn marked(&self, source: &Plane, marks: &[crate::clicks::Mark]) -> &Plane {
    let scratch = self.scratch.get_or_init(|| Plane::new(source.lock().len()));
    {
      let source = source.lock();
      let mut target = scratch.lock();
      if target.len() == source.len() {
        target.copy_from_slice(&source);
      }
      crate::macos::clicks::blend(
        &mut target,
        self.display.0 as usize * 4,
        self.display.0,
        self.display.1,
        marks,
      );
    }
    scratch
  }
  /// The display (desktop cache) size.
  pub(crate) fn display(&self) -> (u32, u32) {
    self.display
  }
  /// The desktop cache, for a capture source to fill.
  pub(crate) fn desktop_lock(&self) -> MutexGuard<'_, Vec<u8>> {
    self.desktop.lock()
  }
  /// Bytes held by the desktop cache and the surface pool.
  pub(crate) fn bytes(&self) -> u64 {
    let surface = self.width as u64 * self.height as u64 * 3 / 2;
    self.display.0 as u64 * self.display.1 as u64 * 4 + surface * self.surfaces.len() as u64
  }
}
impl Picture for Frames {
  type Texture = Plane;
  fn desktop(&self) -> &Plane {
    &self.desktop
  }
  fn surfaces(&self) -> &[Plane] {
    &self.surfaces
  }
  fn width(&self) -> u32 {
    self.width
  }
  fn height(&self) -> u32 {
    self.height
  }
  fn copy_surface(&self, target: u32, source: u32) {
    if let (Some(target), Some(source)) = (
      self.surfaces.get(target as usize),
      self.surfaces.get(source as usize),
    ) && !std::ptr::eq(target, source)
    {
      let source = source.lock();
      target.lock().copy_from_slice(&source);
    }
  }
  fn convert(&self, source: &Plane, slot: usize) -> Result<()> {
    let surface = self
      .surfaces
      .get(slot)
      .ok_or_else(|| EngineError::protocol("Conversion slot out of range"))?;
    let bgra = source.lock();
    let mut nv12 = surface.lock();
    crate::convert::bgra_to_nv12(
      &bgra,
      self.display.0 as usize * 4,
      self.display.0,
      self.display.1,
      self.region,
      &mut nv12,
    )?;
    Ok(())
  }
  fn flush(&self) {}
  fn last_frame(&self, slot: u32, directory: &Path) -> Result<Thumbnail> {
    let surface = self
      .surfaces
      .get(slot as usize)
      .ok_or_else(|| EngineError::protocol("Thumbnail slot out of range"))?
      .lock();
    let (width, height) = (self.width as usize, self.height as usize);
    let picture = Nv12::new(&surface, width, height, width, height)?;
    thumbnail::write(directory, &thumbnail::from_nv12(&picture)?)
  }
}

/// A generated picture that changes every frame, for headless sessions and tests. Its colors
/// follow the Windows synthetic source: red steps with the frame index, green marks each second.
pub(crate) struct Synthetic {
  frame: u64,
  fps: u32,
  started: bool,
  pointer: PointerShape,
}
impl Synthetic {
  pub(crate) fn new(fps: u32) -> Self {
    Self {
      frame: 0,
      fps,
      started: false,
      pointer: PointerShape::default(),
    }
  }
}
impl CaptureSource<Frames> for Synthetic {
  fn start(&self) -> Result<()> {
    Ok(())
  }
  fn stop(&mut self) -> Result<()> {
    self.started = false;
    Ok(())
  }
  fn acquire(&mut self, gpu: &Frames) -> Result<Acquisition> {
    let red = ((self.frame % 251) * 255 / 250) as u8;
    let green = if self.frame % u64::from(self.fps) == u64::from(self.fps) / 2 {
      255
    } else {
      0
    };
    let pixel = [64, green, red, 255];
    let mut desktop = gpu.desktop_lock();
    for chunk in desktop.as_chunks_mut::<4>().0 {
      *chunk = pixel;
    }
    self.started = true;
    Ok(Acquisition::New {
      source_qpc_100ns: None,
    })
  }
  fn valid(&self) -> bool {
    self.started
  }
  fn pointer(&self) -> &PointerShape {
    &self.pointer
  }
  fn pointer_mut(&mut self) -> &mut PointerShape {
    &mut self.pointer
  }
  fn synthetic_index(&mut self, index: u64) {
    self.frame = index;
  }
  fn take_presents(&mut self) -> u32 {
    0
  }
  fn take_pointer_failures(&mut self) -> Vec<EngineError> {
    Vec::new()
  }
}

/// A piece Linux does not have yet; a session never holds one.
pub(crate) enum Absent {}
impl CursorLayer<Frames> for Absent {
  fn compose<'a>(&mut self, _: &'a Frames, _: &PointerShape) -> Result<&'a Plane> {
    match *self {}
  }
}
impl ClickOverlay<Frames> for Absent {
  fn tick(&mut self, _: u64) -> bool {
    match *self {}
  }
  fn pause(&mut self) {
    match *self {}
  }
  fn paint<'a>(&mut self, _: &'a Frames, _: &'a Plane, _: u64) -> Result<&'a Plane> {
    match *self {}
  }
}

/// CPU work is timed by the session loop itself; there is no GPU query to collect.
pub(crate) struct NoGpuTimers;
impl GpuClock<Frames> for NoGpuTimers {
  fn begin(&mut self, _: &Frames) -> Option<usize> {
    None
  }
  fn end(&self, _: &Frames, _: usize) {}
  fn collect(&mut self, _: &Frames, _: &mut Timings) -> Result<()> {
    Ok(())
  }
}

/// The worker loop's short poll timer.
pub(crate) struct Sleeper;
impl Pacer for Sleeper {
  fn wait(&self, microseconds: u32) -> Result<()> {
    std::thread::sleep(std::time::Duration::from_micros(u64::from(microseconds)));
    Ok(())
  }
}

/// The session's capture source: the synthetic picture or the platform's screen stream.
pub(crate) enum Capture<S> {
  Synthetic(Synthetic),
  Stream(S),
}
impl<S: CaptureSource<Frames>> Capture<S> {
  fn source(&self) -> &dyn CaptureSource<Frames> {
    match self {
      Self::Synthetic(source) => source,
      Self::Stream(source) => source,
    }
  }
  fn source_mut(&mut self) -> &mut dyn CaptureSource<Frames> {
    match self {
      Self::Synthetic(source) => source,
      Self::Stream(source) => source,
    }
  }
}
impl<S: CaptureSource<Frames>> CaptureSource<Frames> for Capture<S> {
  fn start(&self) -> Result<()> {
    self.source().start()
  }
  fn stop(&mut self) -> Result<()> {
    self.source_mut().stop()
  }
  fn acquire(&mut self, gpu: &Frames) -> Result<Acquisition> {
    self.source_mut().acquire(gpu)
  }
  fn valid(&self) -> bool {
    self.source().valid()
  }
  fn pointer(&self) -> &PointerShape {
    self.source().pointer()
  }
  fn pointer_mut(&mut self) -> &mut PointerShape {
    self.source_mut().pointer_mut()
  }
  fn synthetic_index(&mut self, index: u64) {
    self.source_mut().synthetic_index(index);
  }
  fn take_presents(&mut self) -> u32 {
    self.source_mut().take_presents()
  }
  fn take_pointer_failures(&mut self) -> Vec<EngineError> {
    self.source_mut().take_pointer_failures()
  }
}

/// Neither source is recreated: a synthetic one is never lost, and a new screen stream needs
/// what only the app can ask for (Linux: the portal; macOS: the display the app chose).
pub(crate) struct FixedDisplay;
impl<M: Media<Gpu = Frames>> DisplaySource<M> for FixedDisplay {
  fn check(&self, _: &Frames) -> Result<()> {
    Ok(())
  }
  fn recreate(&self, _: &Frames, _: &SessionSpec) -> Result<M::Capture> {
    Err(EngineError::new(
      ErrorKind::Capability,
      "capture recreation",
      "A screen stream is not recreated",
    ))
  }
}
