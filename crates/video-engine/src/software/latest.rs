//! The newest frame a screen stream delivered, shared between the stream's own thread, which
//! replaces it, and the session loop, which copies it into the desktop cache when a slot samples
//! it.
use super::frames::Frames;
use crate::{
  EngineError, ErrorKind, Result,
  recorder::{Acquisition, PointerShape},
};
use std::sync::{Arc, Mutex, MutexGuard};

/// The newest frame and the stream's state.
#[derive(Default)]
pub(crate) struct Latest {
  /// Negotiated width and height.
  pub(crate) size: Option<(u32, u32)>,
  /// BGRA rows, `stride` bytes apart.
  pub(crate) pixels: Vec<u8>,
  pub(crate) stride: usize,
  pub(crate) width: u32,
  pub(crate) height: u32,
  /// Presentation time on the session clock (100 ns), when the stream gave one.
  pub(crate) pts: Option<u64>,
  /// Frames received; zero until the first.
  pub(crate) sequence: u64,
  pub(crate) error: Option<EngineError>,
  /// The system ended the stream after frames arrived (the user stopped sharing): the last
  /// picture is held until the host stops the recording, which then saves.
  pub(crate) ended: bool,
}

pub(crate) struct Shared {
  latest: Mutex<Latest>,
  /// The stage the stream's errors name, such as "PipeWire capture".
  stage: &'static str,
}
impl Shared {
  pub(crate) fn new(stage: &'static str) -> Self {
    Self {
      latest: Mutex::new(Latest::default()),
      stage,
    }
  }
  /// The stream callbacks never panic while holding the lock.
  pub(crate) fn lock(&self) -> MutexGuard<'_, Latest> {
    self
      .latest
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }
  /// The stream's own failure, as a lost device.
  pub(crate) fn error(&self, reason: impl Into<String>) -> EngineError {
    EngineError::new(ErrorKind::DeviceLost, self.stage, reason)
  }
  /// The stream ended: before any frame it is a failure, after one the recording keeps its last
  /// picture.
  pub(crate) fn end(&self, cause: EngineError) {
    let mut latest = self.lock();
    if latest.sequence == 0 {
      if latest.error.is_none() {
        latest.error = Some(cause);
      }
    } else if !latest.ended {
      latest.ended = true;
      eprintln!("Screen stream ended; holding the last picture: {cause}");
    }
  }
  pub(crate) fn fail(&self, error: EngineError) {
    let mut latest = self.lock();
    if latest.error.is_none() {
      latest.error = Some(error);
    }
  }
}

/// The session loop's side of a stream: what it has copied so far.
pub(crate) struct Reader {
  pub(crate) shared: Arc<Shared>,
  seen: u64,
  presents: u32,
  valid: bool,
  pointer: PointerShape,
}
impl Reader {
  pub(crate) fn new(shared: Arc<Shared>) -> Self {
    Self {
      shared,
      seen: 0,
      presents: 0,
      valid: false,
      pointer: PointerShape::default(),
    }
  }
  /// Copies a frame newer than the last one into the desktop cache. `running` is false once the
  /// stream was stopped.
  pub(crate) fn acquire(&mut self, gpu: &Frames, running: bool) -> Result<Acquisition> {
    let latest = self.shared.lock();
    if let Some(error) = &latest.error {
      return Err(error.clone());
    }
    if !running {
      return Err(EngineError::protocol("Capture source has been stopped"));
    }
    if latest.sequence == self.seen {
      return Ok(Acquisition::Unchanged);
    }
    if (latest.width, latest.height) != gpu.display() {
      return Err(self.shared.error(format!(
        "The screen changed size to {}x{}",
        latest.width, latest.height
      )));
    }
    let row = latest.width as usize * 4;
    let mut desktop = gpu.desktop_lock();
    for (target, source) in desktop
      .chunks_exact_mut(row)
      .zip(latest.pixels.chunks(latest.stride))
    {
      target.copy_from_slice(
        source
          .get(..row)
          .ok_or_else(|| self.shared.error("A frame row is shorter than the picture"))?,
      );
    }
    let fresh = latest.sequence - self.seen;
    self.presents = self
      .presents
      .saturating_add(u32::try_from(fresh).unwrap_or(u32::MAX));
    self.seen = latest.sequence;
    self.valid = true;
    Ok(Acquisition::New {
      source_qpc_100ns: latest.pts,
    })
  }
  pub(crate) fn invalidate(&mut self) {
    self.valid = false;
  }
  pub(crate) fn valid(&self) -> bool {
    self.valid
  }
  pub(crate) fn pointer(&self) -> &PointerShape {
    &self.pointer
  }
  pub(crate) fn pointer_mut(&mut self) -> &mut PointerShape {
    &mut self.pointer
  }
  pub(crate) fn take_presents(&mut self) -> u32 {
    std::mem::take(&mut self.presents)
  }
}
