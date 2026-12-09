//! Screen capture from a ScreenCaptureKit stream of one display (`sck`), in BGRA at the size the
//! app records the display at (ScreenCaptureKit scales a display shown at a lower scale up to
//! it). Each complete frame replaces the newest picture (`crate::software::latest`), which the
//! session loop copies into the desktop cache when a slot samples it. The cursor is drawn by
//! ScreenCaptureKit, as the compositor draws it on Linux.
use super::sck::{Handlers, Running, Settings};
use crate::software::{
  frames::Frames,
  latest::{Reader, Shared},
};
use crate::{
  EngineError, Result,
  recorder::{Acquisition, CaptureSource, PointerShape},
};
use objc2::runtime::AnyObject;
use objc2_core_graphics::kCGColorSpaceSRGB;
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
  CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
  CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
  CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
use objc2_screen_capture_kit::{SCFrameStatus, SCStreamFrameInfoStatus, SCStreamOutputType};
use std::sync::Arc;

/// The stage ScreenCaptureKit capture errors name.
const STAGE: &str = "ScreenCaptureKit capture";
/// Frames ScreenCaptureKit may hold for this stream at once.
const QUEUE_DEPTH: isize = 6;

/// What a stream records.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
  /// The CoreGraphics display.
  pub(crate) display: u32,
  /// The picture size, the display's size in Flinch's desktop space.
  pub(crate) size: (u32, u32),
  pub(crate) fps: u32,
  pub(crate) cursor: bool,
}

pub(crate) struct ScreenStream {
  reader: Reader,
  stream: Running,
}

impl ScreenStream {
  /// Starts a stream of `target` and waits until ScreenCaptureKit has started it.
  pub(crate) fn connect(target: Target) -> Result<Self> {
    let shared = Arc::new(Shared::new(STAGE));
    let (frames, ends) = (shared.clone(), shared.clone());
    let fps = i32::try_from(target.fps).map_err(|_| EngineError::protocol("Frame rate"))?;
    let stream = Running::start(
      Settings {
        stage: STAGE,
        display: Some(target.display),
        configure: Box::new(move |configuration| {
          // SAFETY: plain property writes on a new configuration.
          unsafe {
            configuration.setWidth(target.size.0 as usize);
            configuration.setHeight(target.size.1 as usize);
            configuration.setPixelFormat(kCVPixelFormatType_32BGRA);
            configuration.setMinimumFrameInterval(CMTime {
              value: 1,
              timescale: fps,
              flags: CMTimeFlags::Valid,
              epoch: 0,
            });
            configuration.setShowsCursor(target.cursor);
            configuration.setQueueDepth(QUEUE_DEPTH);
            configuration.setColorSpaceName(kCGColorSpaceSRGB);
          }
          Ok(())
        }),
        outputs: vec![SCStreamOutputType::Screen],
      },
      Handlers {
        sample: Box::new(move |sample, kind| {
          if kind == SCStreamOutputType::Screen {
            take_frame(sample, &frames);
          }
        }),
        stopped: Box::new(move |reason| {
          ends.end(ends.error(format!("The screen stream ended: {reason}")));
        }),
      },
    )?;
    shared.lock().size = Some(target.size);
    Ok(Self {
      reader: Reader::new(shared),
      stream,
    })
  }

  /// Stops the stream; a failing stop is the stream's failure.
  fn close(&mut self) {
    // Our own stop is not the system ending the stream.
    self.reader.shared.lock().ended = true;
    if let Err(error) = self.stream.stop() {
      self.reader.shared.fail(error);
    }
  }
}

impl Drop for ScreenStream {
  fn drop(&mut self) {
    self.close();
  }
}

/// Whether ScreenCaptureKit marks `sample` as a complete new picture (not idle or blank).
fn complete(sample: &CMSampleBuffer) -> bool {
  // SAFETY: reads the sample's attachments without creating any.
  let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
    return false;
  };
  // SAFETY: CFArray is toll-free bridged to NSArray; each element is a CFDictionary of frame
  // info, which is toll-free bridged to NSDictionary, and the array is retained above.
  let attachments = unsafe {
    &*(objc2_core_foundation::CFRetained::as_ptr(&attachments).as_ptr()
      as *const NSArray<NSDictionary<NSString, AnyObject>>)
  };
  let Some(info) = attachments.firstObject() else {
    return false;
  };
  // SAFETY: SCStreamFrameInfoStatus is a constant key string.
  let Some(status) = info.objectForKey(unsafe { SCStreamFrameInfoStatus }) else {
    return false;
  };
  status
    .downcast_ref::<NSNumber>()
    .is_some_and(|status| status.integerValue() == SCFrameStatus::Complete.0)
}

/// A host time (Core Media's clock, `mach_absolute_time`) in 100 ns units, the session clock.
pub(crate) fn host_time(time: CMTime) -> Option<u64> {
  if !time.flags.contains(CMTimeFlags::Valid) || time.timescale <= 0 || time.value < 0 {
    return None;
  }
  let value = i128::from(time.value) * 10_000_000 / i128::from(time.timescale);
  u64::try_from(value).ok()
}

/// Copies a complete frame into the newest picture.
fn take_frame(sample: &CMSampleBuffer, shared: &Shared) {
  // SAFETY: plain reads of a valid sample buffer.
  if !unsafe { sample.is_valid() } || !complete(sample) {
    return;
  }
  // SAFETY: as above; a complete screen sample carries its picture.
  let Some(picture) = (unsafe { sample.image_buffer() }) else {
    return;
  };
  // SAFETY: as above.
  let pts = host_time(unsafe { sample.presentation_time_stamp() });
  // SAFETY: a valid pixel buffer, unlocked below.
  if unsafe { CVPixelBufferLockBaseAddress(&picture, CVPixelBufferLockFlags::ReadOnly) }
    != kCVReturnSuccess
  {
    shared.fail(shared.error("A frame cannot be read"));
    return;
  }
  let width = CVPixelBufferGetWidth(&picture);
  let height = CVPixelBufferGetHeight(&picture);
  let stride = CVPixelBufferGetBytesPerRow(&picture);
  let base = CVPixelBufferGetBaseAddress(&picture);
  let size = stride.checked_mul(height);
  match (
    u32::try_from(width),
    u32::try_from(height),
    size,
    base.is_null(),
  ) {
    (Ok(width32), Ok(height32), Some(size), false) if stride >= width.saturating_mul(4) => {
      // SAFETY: the locked buffer holds `height` rows of `stride` bytes at `base` until the
      // unlock below.
      let bytes = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), size) };
      let mut latest = shared.lock();
      latest.pixels.clear();
      latest.pixels.extend_from_slice(bytes);
      latest.stride = stride;
      latest.width = width32;
      latest.height = height32;
      latest.pts = pts;
      latest.sequence += 1;
    },
    _ => shared.fail(shared.error("A frame has an unusable layout")),
  }
  // SAFETY: unlocks the lock taken above.
  unsafe { CVPixelBufferUnlockBaseAddress(&picture, CVPixelBufferLockFlags::ReadOnly) };
}

impl CaptureSource<Frames> for ScreenStream {
  fn start(&self) -> Result<()> {
    Ok(())
  }
  fn stop(&mut self) -> Result<()> {
    self.close();
    self.reader.invalidate();
    Ok(())
  }
  fn acquire(&mut self, gpu: &Frames) -> Result<Acquisition> {
    let running = self.stream.running();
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
  fn host_times_become_the_session_clock() {
    let time = |value, timescale, flags| CMTime {
      value,
      timescale,
      flags,
      epoch: 0,
    };
    assert_eq!(
      host_time(time(1_500_000_000, 1_000_000_000, CMTimeFlags::Valid)),
      Some(15_000_000)
    );
    assert_eq!(host_time(time(3, 2, CMTimeFlags::Valid)), Some(15_000_000));
    assert_eq!(host_time(time(1, 1, CMTimeFlags(0))), None);
    assert_eq!(host_time(time(-1, 1, CMTimeFlags::Valid)), None);
    assert_eq!(host_time(time(1, 0, CMTimeFlags::Valid)), None);
  }
}
