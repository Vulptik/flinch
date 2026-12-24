//! macOS's session pieces for the shared recorder: the software pipeline's CPU pictures
//! (`crate::software`), the VideoToolbox encoder service, the fragmented MP4 writer, this
//! process's resource figures and the host-time clock.
use super::encoder::VideoToolboxService;
use super::stream::ScreenStream;
use crate::software::{
  frames::{Absent, Capture, Frames, NoGpuTimers, Sleeper, qpc},
  mp4::Mp4Writer,
  resources::Resources,
};
use crate::{EngineError, Result, recorder::Media};

/// User plus system CPU time of this process, in 100 ns units.
pub(crate) fn process_time() -> Result<u64> {
  // SAFETY: getrusage writes into a zeroed rusage that is not retained.
  let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
  // SAFETY: RUSAGE_SELF and a writable rusage.
  if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
    return Err(EngineError::io(
      "process CPU metrics",
      std::io::Error::last_os_error(),
    ));
  }
  let micros = |time: libc::timeval| -> Option<u64> {
    let seconds = u64::try_from(time.tv_sec).ok()?;
    let micros = u64::try_from(time.tv_usec).ok()?;
    seconds.checked_mul(1_000_000)?.checked_add(micros)
  };
  micros(usage.ru_utime)
    .zip(micros(usage.ru_stime))
    .and_then(|(user, system)| user.checked_add(system))
    .and_then(|total| total.checked_mul(10))
    .ok_or_else(|| EngineError::protocol("Process CPU counter overflow"))
}

/// This process's physical footprint, the figure Activity Monitor shows as its memory: the
/// nearest macOS figure to Windows' private bytes.
pub(crate) fn private_bytes() -> Result<u64> {
  // SAFETY: proc_pid_rusage writes into a zeroed rusage_info_v2 that is not retained.
  let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
  // SAFETY: this process's id, the matching flavor and a writable buffer of its type.
  let status = unsafe {
    libc::proc_pid_rusage(
      libc::getpid(),
      libc::RUSAGE_INFO_V2,
      (&mut info as *mut libc::rusage_info_v2).cast(),
    )
  };
  if status != 0 {
    return Err(EngineError::io(
      "process RAM metrics",
      std::io::Error::last_os_error(),
    ));
  }
  Ok(info.ri_phys_footprint)
}

/// macOS's session pieces: CPU pictures, VideoToolbox and the fragmented MP4 writer.
pub(crate) struct Mac;
impl Media for Mac {
  type Gpu = Frames;
  type Capture = Capture<ScreenStream>;
  type Compositor = Absent;
  type Clicks = crate::software::clicks::ClickLayer;
  type GpuTimers = NoGpuTimers;
  type Encoder = VideoToolboxService;
  type Writer = crate::writer::Writer<Mp4Writer>;
  type Audio = crate::audio::service::AudioService<super::audio::MacAudio>;
  type Resources = Resources;
  type Waiter = Sleeper;
  fn qpc() -> Result<u64> {
    qpc()
  }
  fn access_lost(_: &EngineError) -> bool {
    false
  }
  fn access_denied(_: &EngineError) -> bool {
    false
  }
  fn waiter() -> Result<Sleeper> {
    Ok(Sleeper)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn this_process_reports_its_cpu_and_memory() {
    let first = process_time();
    assert!(first.is_ok(), "{first:?}");
    let memory = private_bytes();
    assert!(memory.is_ok_and(|bytes| bytes > 0));
  }
}
