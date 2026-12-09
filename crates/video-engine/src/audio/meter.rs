//! A live input level for one microphone, read while the settings page shows it. It opens the
//! microphone like a recording would (the desktop shows its microphone-in-use icon meanwhile)
//! and closes it when dropped.
use super::{Endpoint, service::AudioInput};
use crate::{EngineError, Result};
use std::sync::{
  Arc,
  atomic::{AtomicBool, AtomicU32, Ordering},
};

/// A live input level for one microphone.
pub struct LevelMeter {
  stop: Arc<AtomicBool>,
  /// The peak since the last read, as f32 bits.
  peak: Arc<AtomicU32>,
  failure: Arc<std::sync::Mutex<Option<EngineError>>>,
  thread: Option<std::thread::JoinHandle<()>>,
}
impl LevelMeter {
  /// Opens `id` (`None`: the default microphone). Fails when it cannot be opened, with the
  /// stages `MICROPHONE_BLOCKED_STAGE` or `MICROPHONE_MISSING_STAGE` where they apply.
  #[cfg(windows)]
  pub fn open(id: Option<String>) -> Result<Self> {
    Self::watch(crate::windows::audio::AudioCapture::start(
      Endpoint::Microphone,
      id,
    )?)
  }
  /// Opens `id` (`None`: the default microphone). A missing microphone fails with the stage
  /// `MICROPHONE_MISSING_STAGE`.
  #[cfg(not(windows))]
  pub fn open(id: Option<String>) -> Result<Self> {
    use super::service::AudioPlatform;
    #[cfg(target_os = "linux")]
    use crate::linux::audio::LinuxAudio as Platform;
    #[cfg(target_os = "macos")]
    use crate::macos::audio::MacAudio as Platform;
    let mut capture = Platform::open(
      Endpoint::Microphone,
      id,
      Arc::new(crate::watchdog::Watchdog::default()),
    )?;
    capture.begin()?;
    Self::watch(capture)
  }
  fn watch(capture: impl AudioInput + Send + 'static) -> Result<Self> {
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU32::new(0));
    let failure = Arc::new(std::sync::Mutex::new(None));
    let (stopping, level, failed) = (stop.clone(), peak.clone(), failure.clone());
    let thread = std::thread::Builder::new()
      .name("microphone level".into())
      .spawn(move || {
        while !stopping.load(Ordering::Acquire) {
          match capture.try_packet() {
            Ok(Some(packet)) => {
              let loudest = packet
                .data
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
              level.fetch_max(loudest.min(1.0).to_bits(), Ordering::AcqRel);
            },
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(error) => {
              if let Ok(mut slot) = failed.lock() {
                *slot = Some(error);
              }
              break;
            },
          }
        }
        if let Err(error) = capture.finish() {
          eprintln!("Microphone level meter: {error}");
        }
      })
      .map_err(|e| EngineError::io("microphone level thread", e))?;
    Ok(Self {
      stop,
      peak,
      failure,
      thread: Some(thread),
    })
  }
  /// The loudest sample since the last call, 0 to 1. Non-negative f32 bits order like the values,
  /// so the thread can keep the maximum with an integer `fetch_max`.
  pub fn take_peak(&self) -> f32 {
    f32::from_bits(self.peak.swap(0, Ordering::AcqRel))
  }
  /// Why the meter stopped, once: the microphone was unplugged or failed.
  pub fn failure(&self) -> Option<EngineError> {
    self.failure.lock().ok().and_then(|mut slot| slot.take())
  }
}
impl Drop for LevelMeter {
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Release);
    // The loop checks the flag at least every 10 ms and the capture shutdown is bounded.
    if let Some(thread) = self.thread.take()
      && thread.join().is_err()
    {
      eprintln!("Microphone level thread panicked");
    }
  }
}

#[cfg(test)]
mod tests {
  /// Opens the desktop's default microphone through PipeWire and reads its level for two
  /// seconds; play into it meanwhile (`pw-play --target <input> tone.wav`) to see a peak. Run it
  /// in a desktop session: `cargo test -p flinch-video-engine --lib -- --ignored level_meter`.
  #[test]
  #[cfg(target_os = "linux")]
  #[ignore = "opens this desktop's microphone"]
  #[allow(clippy::expect_used)]
  fn level_meter_hears_the_default_microphone() {
    let meter = super::LevelMeter::open(None).expect("open the default microphone");
    let mut loudest = 0.0f32;
    for _ in 0..20 {
      std::thread::sleep(std::time::Duration::from_millis(100));
      loudest = loudest.max(meter.take_peak());
      assert!(meter.failure().is_none());
    }
    println!("loudest sample: {loudest}");
  }

  #[test]
  fn peak_bits_order_like_levels() {
    let mut previous = 0u32;
    for step in 0..=100 {
      let bits = (step as f32 / 100.0).to_bits();
      assert!(bits >= previous);
      previous = bits;
    }
  }
}
