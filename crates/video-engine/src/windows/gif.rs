//! Native GIF from a finished recording, decoded by Media Foundation. The two passes, the
//! writing pipeline and the quality oracle are shared (`crate::gif::offline`).
use super::verify::{self, Geometry};
use crate::Result;
pub use crate::gif::offline::Fidelity;
use crate::gif::offline::{self, ContainerClock, Recording, Source, Step};
use crate::gif::{GifOptions, GifReport};
#[cfg(test)]
use crate::gif::{GifWriter, offline::pipeline};
#[cfg(test)]
use crate::{EngineError, ErrorKind};
#[cfg(test)]
use std::fs;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use windows::Win32::Media::MediaFoundation::IMFSourceReader;

/// Encode `input` (an engine MP4) to `output`. The GIF is written beside the destination and
/// renamed into place only when complete; an existing destination is refused, never replaced.
pub fn encode(input: &Path, output: &Path, options: GifOptions) -> Result<GifReport> {
  offline::encode::<MediaSource>(input, output, options)
}
/// [`encode`] with `checkpoint` run before every decoded frame of both passes and while the
/// writing pass drains, so a caller can cancel; its error ends encoding, removes the partial GIF
/// and is returned unchanged.
pub fn encode_with(
  input: &Path,
  output: &Path,
  options: GifOptions,
  checkpoint: impl FnMut() -> Result<()>,
) -> Result<GifReport> {
  offline::encode_with::<MediaSource>(input, output, options, checkpoint)
}
/// [`encode_with`] on a chosen number of threads and memory budget for frames in flight.
#[cfg(test)]
fn encode_tuned(
  input: &Path,
  output: &Path,
  options: GifOptions,
  checkpoint: impl FnMut() -> Result<()>,
  tuning: (usize, usize),
) -> Result<GifReport> {
  offline::encode_tuned::<MediaSource>(input, output, options, checkpoint, tuning)
}
/// The one-thread writing pass the parallel pipeline replaced.
#[cfg(test)]
fn encode_sequential(input: &Path, output: &Path, options: GifOptions) -> Result<GifReport> {
  offline::encode_sequential::<MediaSource>(input, output, options)
}

/// Independent quality oracle: composite the GIF by its own delays and compare the picture
/// shown at each source frame's time with that frame (RGB PSNR, 100 dB when identical).
/// Works for any GIF writer, so native and FFmpeg output are judged the same way.
pub fn fidelity(source: &Path, gif_path: &Path) -> Result<Fidelity> {
  offline::fidelity::<MediaSource>(source, gif_path)
}

struct MediaSource {
  reader: IMFSourceReader,
  stream: u32,
  clock: ContainerClock,
}
impl Source for MediaSource {
  fn geometry(&mut self) -> Result<Geometry> {
    verify::geometry(&self.reader, self.stream, false)
  }
  fn next(&mut self) -> Result<Step> {
    let (finished, changed, sample) = verify::next(&self.reader, self.stream, true)?;
    let sample = match sample {
      Some(sample) => {
        let (pts, duration) = self.clock.date()?;
        Some((pts, duration, super::mux::sample_bytes(&sample)?))
      },
      None => None,
    };
    if finished {
      self.clock.finish()?;
    }
    Ok(Step {
      finished,
      changed,
      sample,
    })
  }
}
impl Recording for MediaSource {
  /// Media Foundation inside COM, released in the reverse order.
  type Runtime = (super::MediaRuntime, super::Apartment);
  fn runtime() -> Result<Self::Runtime> {
    let com = super::Apartment::new()?;
    let mf = super::MediaRuntime::new()?;
    Ok((mf, com))
  }
  fn open(input: &Path) -> Result<Self> {
    let (starts, end) = verify::video_timeline(input)?;
    let (reader, stream) = verify::video_reader(input)?;
    Ok(MediaSource {
      reader,
      stream,
      clock: ContainerClock {
        starts,
        end,
        next: 0,
      },
    })
  }
}

#[cfg(test)]
#[path = "gif/tests.rs"]
mod tests;
