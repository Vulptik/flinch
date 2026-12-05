//! Native GIF from a Linux recording: the H.264 samples of the engine's fragmented MP4, decoded
//! by rusty_h264 (pure Rust, BSD-2) and fed to the shared two-pass encoder. Frames are dated by
//! container position, as on Windows.
pub use crate::gif::offline::Fidelity;
use crate::gif::offline::{self, ContainerClock, Geometry, Recording, Source, Step};
use crate::gif::{GifOptions, GifReport};
use crate::recovery::{self, children};
use crate::{EngineError, ErrorKind, Result};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Most bytes one fragment's media may hold, so a damaged size cannot exhaust memory.
const MAX_FRAGMENT: u64 = 512 << 20;

/// Encode `input` (an engine MP4) to `output`. The GIF is written beside the destination and
/// renamed into place only when complete; an existing destination is refused, never replaced.
pub fn encode(input: &Path, output: &Path, options: GifOptions) -> Result<GifReport> {
  offline::encode::<H264Source>(input, output, options)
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
  offline::encode_with::<H264Source>(input, output, options, checkpoint)
}
/// How closely a GIF reproduces its source recording (see the shared oracle).
pub fn fidelity(source: &Path, gif_path: &Path) -> Result<Fidelity> {
  offline::fidelity::<H264Source>(source, gif_path)
}

fn invalid(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::Io, "gif input", reason)
}

/// The recording's video track as stored: its picture size, NAL length size and parameter sets.
struct Track {
  size: (u32, u32),
  length_size: usize,
  /// SPS and PPS as Annex B, sent ahead of the first picture.
  parameter_sets: Vec<u8>,
}

/// The one child of `kind`, or an error naming what is missing.
fn child<'a>(boxes: &[([u8; 4], &'a [u8])], kind: &[u8; 4]) -> Result<&'a [u8]> {
  boxes
    .iter()
    .find(|(k, _)| k == kind)
    .map(|(_, data)| *data)
    .ok_or_else(|| invalid(format!("No {} box", String::from_utf8_lossy(kind))))
}

/// Finds the video track in `moov`: its `avc1` sample entry and `avcC` configuration.
fn video_track(moov: &[u8]) -> Result<Track> {
  for (kind, trak) in children(moov)? {
    if &kind != b"trak" {
      continue;
    }
    let mdia = child(&children(trak)?, b"mdia")?;
    let mdia = children(mdia)?;
    if child(&mdia, b"hdlr")?.get(8..12) != Some(b"vide") {
      continue;
    }
    let stbl = child(&children(child(&mdia, b"minf")?)?, b"stbl")?;
    // A full box (version, flags) and an entry count precede the sample entries.
    let stsd = child(&children(stbl)?, b"stsd")?;
    let entries = children(stsd.get(8..).ok_or_else(|| invalid("Short stsd"))?)?;
    let avc1 = child(&entries, b"avc1")?;
    // A visual sample entry: width and height at 24 and 26, then 78 bytes before its boxes.
    let dimension = |at: usize| -> Result<u32> {
      avc1
        .get(at..at + 2)
        .map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])))
        .ok_or_else(|| invalid("Short avc1"))
    };
    let size = (dimension(24)?, dimension(26)?);
    let avcc = child(
      &children(avc1.get(78..).ok_or_else(|| invalid("Short avc1"))?)?,
      b"avcC",
    )?;
    let (length_size, parameter_sets) = avc_configuration(avcc)?;
    return Ok(Track {
      size,
      length_size,
      parameter_sets,
    });
  }
  Err(invalid("No H.264 video track"))
}

/// The NAL length size and the SPS and PPS of an `avcC`, as Annex B.
fn avc_configuration(avcc: &[u8]) -> Result<(usize, Vec<u8>)> {
  let short = || invalid("Short avcC");
  let length_size = usize::from(avcc.get(4).ok_or_else(short)? & 3) + 1;
  let mut at = 5;
  let mut annex_b = Vec::new();
  // SPS count in the low five bits, then PPS count in a full byte.
  for mask in [0x1f, 0xff] {
    let count = avcc.get(at).ok_or_else(short)? & mask;
    at += 1;
    for _ in 0..count {
      let length = avcc
        .get(at..at + 2)
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        .ok_or_else(short)?;
      let unit = avcc.get(at + 2..at + 2 + length).ok_or_else(short)?;
      annex_b.extend_from_slice(&[0, 0, 0, 1]);
      annex_b.extend_from_slice(unit);
      at += 2 + length;
    }
  }
  Ok((length_size, annex_b))
}

/// Splits one fragment's media into pictures as Annex B. A picture begins at a slice whose
/// first macroblock is 0, or at a non-slice unit (SEI) after a slice.
fn pictures(media: &[u8], length_size: usize, out: &mut VecDeque<Vec<u8>>) -> Result<()> {
  let mut at = 0;
  let mut current = Vec::new();
  let mut has_slice = false;
  while at < media.len() {
    let length = media
      .get(at..at + length_size)
      .ok_or_else(|| invalid("Truncated NAL length"))?
      .iter()
      .fold(0usize, |length, byte| (length << 8) | usize::from(*byte));
    let unit = media
      .get(at + length_size..at + length_size + length)
      .ok_or_else(|| invalid("NAL unit beyond its sample"))?;
    at += length_size + length;
    let Some(&header) = unit.first() else {
      continue;
    };
    let slice = matches!(header & 0x1f, 1 | 5);
    // `first_mb_in_slice` is Exp-Golomb: 0 is a single 1 bit.
    let starts = !slice || unit.get(1).is_some_and(|byte| byte & 0x80 != 0);
    if has_slice && starts {
      out.push_back(std::mem::take(&mut current));
      has_slice = false;
    }
    current.extend_from_slice(&[0, 0, 0, 1]);
    current.extend_from_slice(unit);
    has_slice |= slice;
  }
  if !current.is_empty() {
    out.push_back(current);
  }
  Ok(())
}

/// The recording's pictures in order: each fragment's `mdat` read in turn, split into pictures
/// and decoded one at a time.
struct H264Source {
  file: File,
  length: u64,
  at: u64,
  track: Track,
  sent_parameter_sets: bool,
  pending: VecDeque<Vec<u8>>,
  decoder: rusty_h264_decoder::Decoder,
  clock: ContainerClock,
}
impl H264Source {
  /// The next fragment's pictures; false at the end of the file.
  fn read_fragment(&mut self) -> Result<bool> {
    while let Some(header) = recovery::header(&mut self.file, self.at, self.length)? {
      self.at = header.start + header.size;
      if &header.kind != b"mdat" {
        continue;
      }
      let size = header.size - header.header;
      if size > MAX_FRAGMENT {
        return Err(invalid("A fragment exceeds 512 MiB"));
      }
      self
        .file
        .seek(SeekFrom::Start(header.start + header.header))
        .map_err(|e| EngineError::io("gif media seek", e))?;
      let mut media = vec![0; size as usize];
      self
        .file
        .read_exact(&mut media)
        .map_err(|e| EngineError::io("gif media read", e))?;
      pictures(&media, self.track.length_size, &mut self.pending)?;
      return Ok(true);
    }
    Ok(false)
  }
}
impl Source for H264Source {
  fn geometry(&mut self) -> Result<Geometry> {
    let (width, height) = self.track.size;
    Ok(Geometry {
      height: height as usize,
      stride: width as usize,
      display: (width, height),
    })
  }
  fn next(&mut self) -> Result<Step> {
    loop {
      let Some(mut picture) = self.pending.pop_front() else {
        if self.read_fragment()? {
          continue;
        }
        self.clock.finish()?;
        return Ok(Step {
          finished: true,
          changed: false,
          sample: None,
        });
      };
      if !self.sent_parameter_sets {
        self.sent_parameter_sets = true;
        picture.splice(0..0, self.track.parameter_sets.iter().copied());
      }
      let Some(frame) = self
        .decoder
        .decode(&picture)
        .map_err(|e| EngineError::new(ErrorKind::Io, "gif decode", e.to_string()))?
      else {
        continue;
      };
      let (width, height) = (self.track.size.0 as usize, self.track.size.1 as usize);
      if (frame.width, frame.height) != (width, height) {
        return Err(EngineError::protocol(
          "Decoded picture size changed mid-stream",
        ));
      }
      // I420 to NV12: the luma plane, then the chroma planes interleaved.
      let mut nv12 = Vec::with_capacity(width * height * 3 / 2);
      nv12.extend_from_slice(&frame.y);
      for (u, v) in frame.u.iter().zip(&frame.v) {
        nv12.extend_from_slice(&[*u, *v]);
      }
      if nv12.len() != width * height * 3 / 2 {
        return Err(EngineError::protocol("Decoded picture planes are short"));
      }
      self.decoder.recycle_frame(frame);
      let (pts, duration) = self.clock.date()?;
      return Ok(Step {
        finished: false,
        changed: false,
        sample: Some((pts, duration, nv12)),
      });
    }
  }
}
impl Recording for H264Source {
  type Runtime = ();
  fn runtime() -> Result<()> {
    Ok(())
  }
  fn open(input: &Path) -> Result<Self> {
    let (starts, end) = crate::timeline::video_timeline(input)?;
    let mut file = File::open(input).map_err(|e| EngineError::io("gif input open", e))?;
    let length = file
      .metadata()
      .map_err(|e| EngineError::io("gif input size", e))?
      .len();
    let mut at = 0;
    let track = loop {
      let header = recovery::header(&mut file, at, length)?
        .ok_or_else(|| invalid("Recording has no movie header"))?;
      at = header.start + header.size;
      if &header.kind == b"moov" {
        break video_track(&recovery::metadata(&mut file, header)?)?;
      }
    };
    let (width, height) = track.size;
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
      return Err(EngineError::new(
        ErrorKind::Capability,
        "gif input",
        format!("Recording size {width}x{height} is not even"),
      ));
    }
    Ok(Self {
      file,
      length,
      at,
      track,
      sent_parameter_sets: false,
      pending: VecDeque::new(),
      decoder: rusty_h264_decoder::Decoder::new(),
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
