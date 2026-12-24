//! Linux's session pieces for the shared recorder: the software pipeline's CPU pictures
//! (`crate::software`), the x264 encoder service, the fragmented MP4 writer, `/proc` resource
//! samples and the monotonic clock; audio is the shared audio owner with PipeWire and rusty_aac
//! (`audio`). The screen sources draw the pointer themselves; click highlights need the pointer and
//! its buttons, which only the X11 source has.
use super::encoder::X264Service;
use crate::software::{
  frames::{Absent, Capture, Frames, NoGpuTimers, Sleeper, qpc},
  mp4::Mp4Writer,
  resources::Resources,
};
use crate::{EngineError, Result, recorder::Media};

/// User plus system CPU time of this process, in 100 ns units.
pub(crate) fn process_time() -> Result<u64> {
  let stat = std::fs::read_to_string("/proc/self/stat")
    .map_err(|e| EngineError::io("process CPU metrics", e))?;
  // The command name is parenthesized and may hold spaces; fields resume after its last ')'.
  let fields: Vec<&str> = stat
    .rsplit_once(')')
    .map(|(_, rest)| rest.split_whitespace().collect())
    .unwrap_or_default();
  // utime and stime are fields 14 and 15; the state (field 3) is the first after the name.
  let ticks = |field: usize| -> Result<u64> {
    fields
      .get(field - 3)
      .and_then(|value| value.parse().ok())
      .ok_or_else(|| EngineError::protocol("Unreadable /proc/self/stat"))
  };
  // SAFETY: sysconf reads a constant.
  let hertz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
  let hertz = u64::try_from(hertz)
    .ok()
    .filter(|hertz| *hertz > 0)
    .ok_or_else(|| EngineError::protocol("Unknown clock tick rate"))?;
  let total = ticks(14)?
    .checked_add(ticks(15)?)
    .ok_or_else(|| EngineError::protocol("Process CPU counter overflow"))?;
  crate::time::scale(total, crate::time::SECOND, hertz)
}

/// Anonymous resident memory: this process's own pages, the nearest Linux figure to Windows'
/// private bytes.
pub(crate) fn private_bytes() -> Result<u64> {
  let status = std::fs::read_to_string("/proc/self/status")
    .map_err(|e| EngineError::io("process RAM metrics", e))?;
  status
    .lines()
    .find_map(|line| line.strip_prefix("RssAnon:"))
    .and_then(|value| value.trim().strip_suffix("kB"))
    .and_then(|value| value.trim().parse::<u64>().ok())
    .and_then(|kib| kib.checked_mul(1024))
    .ok_or_else(|| EngineError::protocol("Unreadable /proc/self/status"))
}

/// Linux's session pieces: CPU pictures, x264 and the fragmented MP4 writer.
pub(crate) struct Software;
impl Media for Software {
  type Gpu = Frames;
  type Capture = Capture<super::session::Stream>;
  type Compositor = Absent;
  type Clicks = crate::software::clicks::ClickLayer;
  type GpuTimers = NoGpuTimers;
  type Encoder = X264Service;
  type Writer = crate::writer::Writer<Mp4Writer>;
  type Audio = crate::audio::service::AudioService<super::audio::LinuxAudio>;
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
