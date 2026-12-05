//! A recording's container clock: when each sample starts, read from the fragments themselves,
//! for consumers that date decoded output by container position instead of a decoder's clock.
use crate::{
  EngineError, ErrorKind, Result,
  recovery::{self, Inspection},
  time,
};
use std::path::Path;

/// PCM frames one AAC packet decodes to. Audio timing is read only by the Windows verifier.
#[cfg(windows)]
pub(crate) const AAC_FRAMES: u64 = 1024;
/// Rate of the PCM the verifier requests from the AAC decoder (`mux::audio_type`).
#[cfg(windows)]
const PCM_RATE: u64 = 48_000;
/// Container presentation times for decoded output. The native pipeline has no B-frames, so the
/// k-th decoded video frame is the k-th container sample; each AAC packet decodes to 1024 PCM
/// frames, so a PCM position maps to its packet's container start plus its offset inside it.
pub(crate) struct Timeline {
  /// Video sample starts in 100 ns.
  pub(crate) video: Vec<i64>,
  /// Audio packet starts in the audio track's ticks, and those ticks per second.
  #[cfg(windows)]
  audio: Vec<u64>,
  #[cfg(windows)]
  audio_scale: u64,
}
impl Timeline {
  pub(crate) fn new(structure: &Inspection) -> Result<Self> {
    let track = |handler: &[u8; 4]| {
      structure
        .track_media
        .iter()
        .find(|track| track.handler.as_ref() == Some(handler))
    };
    let video = track(b"vide").ok_or_else(|| EngineError::protocol("No video track"))?;
    if video.timescale == 0 || video.sample_starts.len() as u64 != video.samples {
      return Err(EngineError::protocol(
        "Container video timeline is incomplete",
      ));
    }
    let video = video
      .sample_starts
      .iter()
      .map(|start| {
        time::scale(*start, time::SECOND, u64::from(video.timescale)).and_then(|value| {
          i64::try_from(value).map_err(|_| EngineError::protocol("Video time overflow"))
        })
      })
      .collect::<Result<Vec<_>>>()?;
    #[cfg(windows)]
    let (audio, audio_scale) = match track(b"soun") {
      Some(audio) if audio.timescale == 0 => {
        return Err(EngineError::protocol(
          "Container audio timeline is incomplete",
        ));
      },
      Some(audio) => (audio.sample_starts.clone(), u64::from(audio.timescale)),
      None => (Vec::new(), 1),
    };
    Ok(Self {
      video,
      #[cfg(windows)]
      audio,
      #[cfg(windows)]
      audio_scale,
    })
  }
  /// Container time of the `index`-th decoded video frame.
  #[cfg(windows)]
  pub(crate) fn video(&self, index: u64) -> Result<i64> {
    usize::try_from(index)
      .ok()
      .and_then(|index| self.video.get(index))
      .copied()
      .ok_or_else(|| {
        EngineError::protocol(format!(
          "Decoder produced video frame {index} but the container holds {}",
          self.video.len()
        ))
      })
  }
  /// PCM frames the container's AAC packets decode to.
  #[cfg(windows)]
  pub(crate) fn audio_frames(&self) -> u64 {
    self.audio.len() as u64 * AAC_FRAMES
  }
  /// Container time in ms of decoded PCM frame `position`, and whether it lies past the last
  /// packet (then it continues that packet's spacing, and the caller counts it).
  #[cfg(windows)]
  pub(crate) fn audio_ms(&self, position: u64) -> Result<(f64, bool)> {
    let last = self
      .audio
      .len()
      .checked_sub(1)
      .ok_or_else(|| EngineError::protocol("Container has no audio packets"))?;
    let packet = usize::try_from(position / AAC_FRAMES).unwrap_or(usize::MAX);
    let (start, extra) = if packet <= last {
      (self.audio[packet], 0)
    } else {
      (self.audio[last], (packet - last) as u64)
    };
    let inside = (extra * AAC_FRAMES + position % AAC_FRAMES) as f64 / PCM_RATE as f64;
    Ok((
      (start as f64 / self.audio_scale as f64 + inside) * 1000.0,
      packet > last,
    ))
  }
}
/// Container video sample starts and the video track's end (100 ns), for consumers that date
/// decoded frames by container position instead of the decoder's clock (GIF conversion).
pub(crate) fn video_timeline(path: &Path) -> Result<(Vec<i64>, i64)> {
  let structure = recovery::inspect_timeline(path)?;
  if structure.truncated {
    return Err(EngineError::new(
      ErrorKind::Io,
      "decode",
      "File has an incomplete fragment",
    ));
  }
  let end = structure
    .track_media
    .iter()
    .find(|track| track.handler.as_ref() == Some(b"vide"))
    .map(|track| track.end_100ns)
    .ok_or_else(|| EngineError::protocol("No video track"))?;
  let end = i64::try_from(end).map_err(|_| EngineError::protocol("Video time overflow"))?;
  Ok((Timeline::new(&structure)?.video, end))
}
