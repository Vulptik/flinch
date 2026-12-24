//! The software recording pipeline shared by Linux and macOS: CPU pictures, the fragmented MP4
//! writer, AAC through rusty_aac, and GIF from a finished recording through rusty_h264.
pub(crate) mod aac;
pub(crate) mod clicks;
pub(crate) mod frames;
pub mod gif;
pub(crate) mod latest;
pub mod mp4;
pub(crate) mod resources;
pub(crate) mod session;

use crate::{
  Result,
  types::{AudioLayout, EncodedPacket},
  watchdog::Watchdog,
};
use mp4::Mp4Writer;
use std::{path::Path, sync::Arc};

impl crate::writer::Container for Mp4Writer {
  type Runtime = ();
  fn runtime(_: &Arc<Watchdog>) -> Result<()> {
    Ok(())
  }
  fn create(
    path: &Path,
    width: u32,
    height: u32,
    _fps: u32,
    extra: &[u8],
    audio: Option<&AudioLayout>,
  ) -> Result<Self> {
    Mp4Writer::create(path, width, height, extra, audio)
  }
  fn write(&mut self, packet: EncodedPacket) -> Result<()> {
    self.push(packet)
  }
  fn finish_at(self, video_end: Option<u64>) -> Result<()> {
    self.finish(video_end)
  }
  fn qpc() -> Result<u64> {
    frames::qpc()
  }
}
