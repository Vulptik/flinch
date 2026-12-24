//! A fragmented MP4 writer for H.264 video and, when the recording has sound, AAC: `ftyp` and
//! `moov` (an `avc1` track with its `avcC` and BT.709 limited-range `colr`, and an `mp4a` track
//! with its `esds`), then one `moof`+`mdat` pair per fragment holding both tracks' samples. The
//! video timescale is the engine's 100 ns clock, so packet times map exactly; audio counts its 48
//! kHz frames, and its edit list skips the encoder's priming frame (`aac::PRIMING_FRAMES`). Like
//! the Windows writer it holds the newest video sample until the next one dates its end, and the
//! stop cut lengthens (never shortens) the last one. A fragment closes once its video spans a
//! second, so a crash loses at most that much and memory holds only one second of media.
use super::aac::PRIMING_FRAMES;
use crate::{
  EngineError, ErrorKind, Result,
  types::{AudioLayout, EncodedPacket, Track},
};
use std::{
  fs::File,
  io::{BufWriter, Write},
  path::Path,
};

/// Media ticks per second: 100 ns, the engine's clock.
const TIMESCALE: u32 = 10_000_000;
/// Audio ticks per second: one per 48 kHz frame.
const AUDIO_TIMESCALE: u32 = 48_000;
/// A fragment closes once it spans this long.
const FRAGMENT_SPAN: u64 = TIMESCALE as u64;
const SYNC_SAMPLE: u32 = 0x0200_0000;
const NON_SYNC_SAMPLE: u32 = 0x0101_0000;

fn invalid(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::Protocol, "mp4 writer", reason)
}

fn io(stage: &'static str) -> impl Fn(std::io::Error) -> EngineError {
  move |error| EngineError::io(stage, error)
}

/// One box: size, type, payload.
fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>> {
  let size = u32::try_from(payload.len() + 8).map_err(|_| invalid("Box exceeds 4 GiB"))?;
  let mut out = Vec::with_capacity(payload.len() + 8);
  out.extend_from_slice(&size.to_be_bytes());
  out.extend_from_slice(kind);
  out.extend_from_slice(payload);
  Ok(out)
}

/// A full box: version and flags before the payload.
fn full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Result<Vec<u8>> {
  let mut data = Vec::with_capacity(payload.len() + 4);
  data.push(version);
  data.extend_from_slice(&flags.to_be_bytes()[1..]);
  data.extend_from_slice(payload);
  mp4_box(kind, &data)
}

/// NAL units of an Annex B stream, without their start codes.
fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
  let mut starts = Vec::new();
  let mut index = 0;
  while index + 3 <= stream.len() {
    if stream[index..index + 3] == [0, 0, 1] {
      starts.push(index + 3);
      index += 3;
    } else {
      index += 1;
    }
  }
  starts
    .iter()
    .enumerate()
    .map(|(position, &start)| {
      let mut end = starts
        .get(position + 1)
        .map_or(stream.len(), |next| next - 3);
      // A four-byte start code leaves its leading zero on the previous unit.
      while end > start && stream[end - 1] == 0 {
        end -= 1;
      }
      &stream[start..end]
    })
    .filter(|unit| !unit.is_empty())
    .collect()
}

/// The `avcC` decoder configuration from Annex B SPS and PPS.
fn avc_configuration(parameter_sets: &[u8]) -> Result<Vec<u8>> {
  let units = nal_units(parameter_sets);
  let sps: Vec<&[u8]> = units.iter().copied().filter(|u| u[0] & 0x1f == 7).collect();
  let pps: Vec<&[u8]> = units.iter().copied().filter(|u| u[0] & 0x1f == 8).collect();
  let first = sps
    .first()
    .filter(|sps| sps.len() >= 4)
    .ok_or_else(|| invalid("Parameter sets have no usable SPS"))?;
  if pps.is_empty() || sps.len() > 31 || pps.len() > 255 {
    return Err(invalid(
      "Parameter sets need one to 31 SPS and one to 255 PPS",
    ));
  }
  let mut data = vec![
    1,
    first[1],
    first[2],
    first[3],
    0xff,
    0xe0 | sps.len() as u8,
  ];
  for unit in &sps {
    let length = u16::try_from(unit.len()).map_err(|_| invalid("SPS too long"))?;
    data.extend_from_slice(&length.to_be_bytes());
    data.extend_from_slice(unit);
  }
  data.push(pps.len() as u8);
  for unit in &pps {
    let length = u16::try_from(unit.len()).map_err(|_| invalid("PPS too long"))?;
    data.extend_from_slice(&length.to_be_bytes());
    data.extend_from_slice(unit);
  }
  // High profiles carry 4:2:0, 8-bit and no SPS extensions explicitly.
  if matches!(first[1], 100 | 110 | 122 | 144) {
    data.extend_from_slice(&[0xfc | 1, 0xf8, 0xf8, 0]);
  }
  mp4_box(b"avcC", &data)
}

/// One sample as stored: length-prefixed NAL units, parameter sets and delimiters left to `avcC`.
fn sample_data(packet: &[u8]) -> Result<Vec<u8>> {
  let mut out = Vec::with_capacity(packet.len() + 16);
  for unit in nal_units(packet) {
    if matches!(unit[0] & 0x1f, 7..=9) {
      continue;
    }
    let length = u32::try_from(unit.len()).map_err(|_| invalid("NAL unit exceeds 4 GiB"))?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(unit);
  }
  if out.is_empty() {
    return Err(invalid("Packet holds no picture data"));
  }
  Ok(out)
}

/// A track's id in the file, counted from one in `Track::index` order.
fn track_id(track: Track) -> u32 {
  track.index() as u32 + 1
}

/// The track name an editor shows, NUL-terminated.
fn handler_name(track: Track) -> &'static [u8] {
  match track {
    Track::SystemAudio => b"System Audio\0",
    Track::MicrophoneAudio => b"Microphone\0",
    Track::Video | Track::Audio => b"SoundHandler\0",
  }
}

/// An audio track: AAC-LC 48 kHz stereo, with `config` (its AudioSpecificConfig) in the `esds`.
/// All of them are alternatives of one group and only the mix is enabled, so a player that plays
/// every enabled track, as QuickTime does, never plays the same sound twice.
fn audio_track(track: Track, config: &[u8], matrix: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
  let config_len = u8::try_from(config.len())
    .ok()
    .filter(|len| *len < 0x60)
    .ok_or_else(|| invalid("AudioSpecificConfig too long"))?;
  let mut tkhd = vec![0u8; 8];
  tkhd.extend_from_slice(&track_id(track).to_be_bytes());
  tkhd.extend_from_slice(&[0; 4]);
  tkhd.extend_from_slice(&0u32.to_be_bytes()); // duration
  tkhd.extend_from_slice(&[0; 8]);
  tkhd.extend_from_slice(&[0; 2]); // layer
  tkhd.extend_from_slice(&1u16.to_be_bytes()); // alternate group
  tkhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
  tkhd.extend_from_slice(&[0; 2]);
  tkhd.extend_from_slice(matrix);
  tkhd.extend_from_slice(&[0; 8]); // no picture size
  let flags = if track == Track::Audio { 3 } else { 2 }; // enabled, in movie
  let tkhd = full_box(b"tkhd", 0, flags, &tkhd)?;
  // One edit from the first frame after the priming, to the end of the media.
  let mut elst = 1u32.to_be_bytes().to_vec();
  elst.extend_from_slice(&0u32.to_be_bytes()); // segment duration: fragments carry it
  let priming = u32::try_from(PRIMING_FRAMES).map_err(|_| invalid("Priming too long"))?;
  elst.extend_from_slice(&priming.to_be_bytes()); // media time
  elst.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
  let edts = mp4_box(b"edts", &full_box(b"elst", 0, 0, &elst)?)?;
  let mut mdhd = vec![0u8; 8];
  mdhd.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
  mdhd.extend_from_slice(&0u32.to_be_bytes());
  mdhd.extend_from_slice(&0x55c4u16.to_be_bytes()); // language "und"
  mdhd.extend_from_slice(&[0; 2]);
  let mdhd = full_box(b"mdhd", 0, 0, &mdhd)?;
  let hdlr = full_box(
    b"hdlr",
    0,
    0,
    &[
      &b"\0\0\0\0soun\0\0\0\0\0\0\0\0\0\0\0\0"[..],
      handler_name(track),
    ]
    .concat(),
  )?;
  // ES descriptor: decoder configuration (MPEG-4 audio, audio stream) with the AAC configuration,
  // then the MP4 sync-layer descriptor.
  let mut decoder = vec![0x40, 0x15, 0, 0, 0];
  decoder.extend_from_slice(&192_000u32.to_be_bytes()); // maximum bitrate
  decoder.extend_from_slice(&192_000u32.to_be_bytes()); // average bitrate
  decoder.extend_from_slice(&[0x05, config_len]);
  decoder.extend_from_slice(config);
  let decoder_len = u8::try_from(decoder.len()).map_err(|_| invalid("Decoder config too long"))?;
  let mut es = vec![0, 0, 0]; // ES id, flags
  es.extend_from_slice(&[0x04, decoder_len]);
  es.extend_from_slice(&decoder);
  es.extend_from_slice(&[0x06, 1, 0x02]);
  let es_len = u8::try_from(es.len()).map_err(|_| invalid("ES descriptor too long"))?;
  let mut esds = vec![0x03, es_len];
  esds.extend_from_slice(&es);
  let mut mp4a = vec![0u8; 6];
  mp4a.extend_from_slice(&1u16.to_be_bytes()); // data reference index
  mp4a.extend_from_slice(&[0; 8]);
  mp4a.extend_from_slice(&2u16.to_be_bytes()); // channels
  mp4a.extend_from_slice(&16u16.to_be_bytes()); // sample size
  mp4a.extend_from_slice(&[0; 4]);
  mp4a.extend_from_slice(&(AUDIO_TIMESCALE << 16).to_be_bytes());
  mp4a.extend(full_box(b"esds", 0, 0, &esds)?);
  let mut stsd = 1u32.to_be_bytes().to_vec();
  stsd.extend(mp4_box(b"mp4a", &mp4a)?);
  let stbl = [
    full_box(b"stsd", 0, 0, &stsd)?,
    full_box(b"stts", 0, 0, &[0; 4])?,
    full_box(b"stsc", 0, 0, &[0; 4])?,
    full_box(b"stsz", 0, 0, &[0; 8])?,
    full_box(b"stco", 0, 0, &[0; 4])?,
  ]
  .concat();
  let dinf = mp4_box(
    b"dinf",
    &full_box(
      b"dref",
      0,
      0,
      &[&1u32.to_be_bytes()[..], &full_box(b"url ", 0, 1, &[])?].concat(),
    )?,
  )?;
  let minf = mp4_box(
    b"minf",
    &[
      full_box(b"smhd", 0, 0, &[0; 4])?,
      dinf,
      mp4_box(b"stbl", &stbl)?,
    ]
    .concat(),
  )?;
  let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat())?;
  let trak = mp4_box(b"trak", &[tkhd, edts, mdia].concat())?;
  let mut trex = track_id(track).to_be_bytes().to_vec();
  trex.extend_from_slice(&1u32.to_be_bytes()); // sample description
  trex.extend_from_slice(&[0; 12]); // default duration, size, flags
  Ok((trak, full_box(b"trex", 0, 0, &trex)?))
}

fn initialization(
  width: u32,
  height: u32,
  parameter_sets: &[u8],
  audio: Option<&AudioLayout>,
) -> Result<Vec<u8>> {
  let (w16, h16) = (
    u16::try_from(width).map_err(|_| invalid("Width exceeds 65535"))?,
    u16::try_from(height).map_err(|_| invalid("Height exceeds 65535"))?,
  );
  let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isomiso2avc1iso6mp41")?;
  let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
  let matrix: Vec<u8> = matrix.iter().flat_map(|v| v.to_be_bytes()).collect();

  let mut mvhd = vec![0u8; 8]; // creation and modification times
  mvhd.extend_from_slice(&1000u32.to_be_bytes());
  mvhd.extend_from_slice(&0u32.to_be_bytes()); // duration: fragments carry it
  mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
  mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
  mvhd.extend_from_slice(&[0; 10]);
  mvhd.extend_from_slice(&matrix);
  mvhd.extend_from_slice(&[0; 24]);
  let next_track = 2 + audio.map_or(0, |audio| audio.tracks.len() as u32);
  mvhd.extend_from_slice(&next_track.to_be_bytes()); // next track id
  let mvhd = full_box(b"mvhd", 0, 0, &mvhd)?;

  let mut tkhd = vec![0u8; 8];
  tkhd.extend_from_slice(&1u32.to_be_bytes()); // track id
  tkhd.extend_from_slice(&[0; 4]);
  tkhd.extend_from_slice(&0u32.to_be_bytes()); // duration
  tkhd.extend_from_slice(&[0; 8]);
  tkhd.extend_from_slice(&[0; 4]); // layer, alternate group
  tkhd.extend_from_slice(&[0; 4]); // volume, reserved
  tkhd.extend_from_slice(&matrix);
  tkhd.extend_from_slice(&(u32::from(w16) << 16).to_be_bytes());
  tkhd.extend_from_slice(&(u32::from(h16) << 16).to_be_bytes());
  let tkhd = full_box(b"tkhd", 0, 3, &tkhd)?; // enabled, in movie

  let mut mdhd = vec![0u8; 8];
  mdhd.extend_from_slice(&TIMESCALE.to_be_bytes());
  mdhd.extend_from_slice(&0u32.to_be_bytes());
  mdhd.extend_from_slice(&0x55c4u16.to_be_bytes()); // language "und"
  mdhd.extend_from_slice(&[0; 2]);
  let mdhd = full_box(b"mdhd", 0, 0, &mdhd)?;
  let hdlr = full_box(
    b"hdlr",
    0,
    0,
    b"\0\0\0\0vide\0\0\0\0\0\0\0\0\0\0\0\0VideoHandler\0",
  )?;

  let mut avc1 = vec![0u8; 6];
  avc1.extend_from_slice(&1u16.to_be_bytes()); // data reference index
  avc1.extend_from_slice(&[0; 16]);
  avc1.extend_from_slice(&w16.to_be_bytes());
  avc1.extend_from_slice(&h16.to_be_bytes());
  avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
  avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes());
  avc1.extend_from_slice(&[0; 4]);
  avc1.extend_from_slice(&1u16.to_be_bytes()); // frames per sample
  avc1.extend_from_slice(&[0; 32]); // compressor name
  avc1.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
  avc1.extend_from_slice(&0xffffu16.to_be_bytes()); // no color table
  avc1.extend(avc_configuration(parameter_sets)?);
  // BT.709 primaries, transfer and matrix, limited range: what the encoder signals.
  avc1.extend(mp4_box(b"colr", b"nclx\0\x01\0\x01\0\x01\0")?);
  let avc1 = mp4_box(b"avc1", &avc1)?;
  let mut stsd = 1u32.to_be_bytes().to_vec();
  stsd.extend(avc1);
  let stbl = [
    full_box(b"stsd", 0, 0, &stsd)?,
    full_box(b"stts", 0, 0, &[0; 4])?,
    full_box(b"stsc", 0, 0, &[0; 4])?,
    full_box(b"stsz", 0, 0, &[0; 8])?,
    full_box(b"stco", 0, 0, &[0; 4])?,
  ]
  .concat();
  let dinf = mp4_box(
    b"dinf",
    &full_box(
      b"dref",
      0,
      0,
      &[&1u32.to_be_bytes()[..], &full_box(b"url ", 0, 1, &[])?].concat(),
    )?,
  )?;
  let minf = mp4_box(
    b"minf",
    &[
      full_box(b"vmhd", 0, 1, &[0; 8])?,
      dinf,
      mp4_box(b"stbl", &stbl)?,
    ]
    .concat(),
  )?;
  let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat())?;
  let trak = mp4_box(b"trak", &[tkhd, mdia].concat())?;
  let mut trex = 1u32.to_be_bytes().to_vec(); // track id
  trex.extend_from_slice(&1u32.to_be_bytes()); // sample description
  trex.extend_from_slice(&[0; 12]); // default duration, size, flags
  let mut trex = full_box(b"trex", 0, 0, &trex)?;
  let mut moov = [mvhd, trak].concat();
  for track in audio.map_or(&[][..], |audio| audio.tracks) {
    let config = audio.map_or(&[][..], |audio| &audio.extra);
    let (audio_trak, audio_trex) = audio_track(*track, config, &matrix)?;
    moov.extend(audio_trak);
    trex.extend(audio_trex);
  }
  moov.extend(mp4_box(b"mvex", &trex)?);
  Ok([ftyp, mp4_box(b"moov", &moov)?].concat())
}

/// One track's run in a fragment: its `traf` once the sample data's offset is known.
fn track_fragment(
  track: u32,
  start: u64,
  samples: &[Sample],
  video: bool,
  data_offset: usize,
) -> Result<Vec<u8>> {
  let count = u32::try_from(samples.len()).map_err(|_| invalid("Fragment too long"))?;
  // Track, sample data based at this moof.
  let tfhd = full_box(b"tfhd", 0, 0x02_0000, &track.to_be_bytes())?;
  let tfdt = full_box(b"tfdt", 1, 0, &start.to_be_bytes())?;
  let mut trun = count.to_be_bytes().to_vec();
  let offset = u32::try_from(data_offset).map_err(|_| invalid("Fragment too large"))?;
  trun.extend_from_slice(&offset.to_be_bytes());
  for sample in samples {
    let size = u32::try_from(sample.data.len()).map_err(|_| invalid("Sample too large"))?;
    trun.extend_from_slice(&sample.duration.to_be_bytes());
    trun.extend_from_slice(&size.to_be_bytes());
    if video {
      let flags = if sample.keyframe {
        SYNC_SAMPLE
      } else {
        NON_SYNC_SAMPLE
      };
      trun.extend_from_slice(&flags.to_be_bytes());
    }
  }
  // Data offset, then per-sample duration and size, and for video the sample flags.
  let trun = full_box(b"trun", 0, if video { 0x0701 } else { 0x0301 }, &trun)?;
  mp4_box(b"traf", &[tfhd, tfdt, trun].concat())
}

/// The size of `track_fragment`'s box for `count` samples.
fn track_fragment_len(count: usize, video: bool) -> usize {
  let entry = if video { 12 } else { 8 };
  8 + 16 + 20 + 12 + 4 + 4 + count * entry
}

struct Sample {
  data: Vec<u8>,
  duration: u32,
  keyframe: bool,
}

/// An audio track's samples waiting for their fragment, in 48 kHz frames.
struct AudioRun {
  track: Track,
  fragment: Vec<Sample>,
  fragment_start: u64,
  next: Option<u64>,
}

/// Writes one video track and up to three AAC tracks. Packets of each track must arrive in
/// presentation order; video has no B frames, audio no gaps.
pub struct Mp4Writer {
  file: BufWriter<File>,
  pending: Option<EncodedPacket>,
  fragment: Vec<Sample>,
  fragment_start: u64,
  fragment_span: u64,
  next_time: Option<u64>,
  sequence: u32,
  samples: u64,
  audio: Vec<AudioRun>,
}

impl Mp4Writer {
  /// Creates `path` (never replacing a file) and writes the initialization segment.
  pub fn create(
    path: &Path,
    width: u32,
    height: u32,
    parameter_sets: &[u8],
    audio: Option<&AudioLayout>,
  ) -> Result<Self> {
    let head = initialization(width, height, parameter_sets, audio)?;
    let file = std::fs::OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(path)
      .map_err(io("mp4 create"))?;
    let mut file = BufWriter::with_capacity(1 << 20, file);
    file.write_all(&head).map_err(io("mp4 header write"))?;
    Ok(Self {
      file,
      pending: None,
      fragment: Vec::new(),
      fragment_start: 0,
      fragment_span: 0,
      next_time: None,
      sequence: 0,
      samples: 0,
      audio: audio
        .map_or(&[][..], |audio| audio.tracks)
        .iter()
        .map(|track| AudioRun {
          track: *track,
          fragment: Vec::new(),
          fragment_start: 0,
          next: None,
        })
        .collect(),
    })
  }

  /// Video samples written or held so far.
  pub fn samples(&self) -> u64 {
    self.samples + u64::from(self.pending.is_some())
  }

  /// Takes the next packet; the one before it is written now that its end is known.
  pub fn push(&mut self, packet: EncodedPacket) -> Result<()> {
    packet.validate()?;
    if packet.track != Track::Video {
      return self.push_audio(packet);
    }
    if let Some(previous) = self.pending.take() {
      let gap = packet
        .pts
        .checked_sub(previous.pts)
        .filter(|gap| *gap > 0)
        .ok_or_else(|| invalid("Video timestamps must increase"))?;
      self.append(previous, gap.unsigned_abs())?;
    } else if self.next_time.is_none() && packet.pts != 0 {
      return Err(invalid("The first video packet must start at zero"));
    }
    self.pending = Some(packet);
    Ok(())
  }

  /// An AAC access unit, dated in 100 ns: its 48 kHz frames follow the previous unit's.
  fn push_audio(&mut self, packet: EncodedPacket) -> Result<()> {
    let audio = self
      .audio
      .iter_mut()
      .find(|run| run.track == packet.track)
      .ok_or_else(|| invalid("Audio without its audio track"))?;
    let frames = |time: u64| {
      u64::try_from(
        (u128::from(time) * u128::from(AUDIO_TIMESCALE)).div_ceil(u128::from(TIMESCALE)),
      )
      .map_err(|_| invalid("Audio time out of range"))
    };
    let start = frames(packet.pts.unsigned_abs())?;
    let end = frames(packet.pts.unsigned_abs() + packet.duration)?;
    if audio.next.is_some_and(|next| next != start) {
      return Err(invalid("Audio samples must be contiguous"));
    }
    if end <= start {
      return Err(invalid("Audio sample has no duration"));
    }
    if audio.fragment.is_empty() {
      audio.fragment_start = start;
    }
    audio.fragment.push(Sample {
      data: packet.data,
      duration: u32::try_from(end - start).map_err(|_| invalid("Audio sample too long"))?,
      keyframe: true,
    });
    audio.next = Some(end);
    Ok(())
  }

  fn append(&mut self, packet: EncodedPacket, duration: u64) -> Result<()> {
    let start = packet.pts.unsigned_abs();
    if self.next_time.is_some_and(|next| next != start) {
      return Err(invalid("Video samples must be contiguous"));
    }
    if !self.fragment.is_empty() && self.fragment_span >= FRAGMENT_SPAN {
      self.write_fragment()?;
    }
    if self.fragment.is_empty() {
      self.fragment_start = start;
      self.fragment_span = 0;
    }
    let duration = u32::try_from(duration).map_err(|_| invalid("Sample lasts over 7 minutes"))?;
    self.fragment.push(Sample {
      data: sample_data(&packet.data)?,
      duration,
      keyframe: packet.keyframe,
    });
    self.fragment_span += u64::from(duration);
    self.next_time = Some(start + u64::from(duration));
    self.samples += 1;
    Ok(())
  }

  fn write_fragment(&mut self) -> Result<()> {
    let audio: Vec<(Track, u64, Vec<Sample>)> = self
      .audio
      .iter_mut()
      .filter(|run| !run.fragment.is_empty())
      .map(|run| {
        (
          run.track,
          run.fragment_start,
          std::mem::take(&mut run.fragment),
        )
      })
      .collect();
    if self.fragment.is_empty() && audio.is_empty() {
      return Ok(());
    }
    self.sequence += 1;
    let mfhd = full_box(b"mfhd", 0, 0, &self.sequence.to_be_bytes())?;
    let video = !self.fragment.is_empty();
    let moof_len = 8
      + mfhd.len()
      + if video {
        track_fragment_len(self.fragment.len(), true)
      } else {
        0
      }
      + audio
        .iter()
        .map(|(_, _, samples)| track_fragment_len(samples.len(), false))
        .sum::<usize>();
    // The video samples come first in the mdat, then each audio track's.
    let bytes = |samples: &[Sample]| samples.iter().map(|s| s.data.len()).sum::<usize>();
    let mut payload = bytes(&self.fragment);
    let mut moof = mfhd;
    if video {
      moof.extend(track_fragment(
        1,
        self.fragment_start,
        &self.fragment,
        true,
        moof_len + 8,
      )?);
    }
    for (track, start, samples) in &audio {
      moof.extend(track_fragment(
        track_id(*track),
        *start,
        samples,
        false,
        moof_len + 8 + payload,
      )?);
      payload += bytes(samples);
    }
    let moof = mp4_box(b"moof", &moof)?;
    if moof.len() != moof_len {
      return Err(invalid("Fragment header size mismatch"));
    }
    let mdat_size = u32::try_from(payload + 8).map_err(|_| invalid("Fragment exceeds 4 GiB"))?;
    self
      .file
      .write_all(&moof)
      .map_err(io("mp4 fragment write"))?;
    self
      .file
      .write_all(&mdat_size.to_be_bytes())
      .and_then(|_| self.file.write_all(b"mdat"))
      .map_err(io("mp4 fragment write"))?;
    let audio_samples = audio.into_iter().flat_map(|(_, _, samples)| samples);
    for sample in self.fragment.drain(..).chain(audio_samples) {
      self
        .file
        .write_all(&sample.data)
        .map_err(io("mp4 fragment write"))?;
    }
    // Each finished fragment reaches the system at once, so a crash of this process loses at
    // most the fragment in progress and recovery keeps the rest.
    self.file.flush().map_err(io("mp4 fragment flush"))
  }

  /// Writes the held sample, lengthened to `video_end` (100 ns) when that is later than its own
  /// end, then the last fragment, and syncs the file.
  pub fn finish(mut self, video_end: Option<u64>) -> Result<()> {
    let last = self
      .pending
      .take()
      .ok_or_else(|| invalid("No video was written"))?;
    let start = last.pts.unsigned_abs();
    let own_end = start + last.duration;
    let end = video_end.map_or(own_end, |cut| cut.max(own_end));
    self.append(last, end - start)?;
    self.write_fragment()?;
    let file = self
      .file
      .into_inner()
      .map_err(|error| EngineError::io("mp4 flush", error.into_error()))?;
    file.sync_all().map_err(io("mp4 sync"))
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures only; production remains deny.
pub(crate) mod tests {
  use super::*;

  /// The fixture's picture `index`: a gradient over grey chroma that moves 4 pixels a frame.
  pub(crate) fn picture(width: usize, height: usize, index: u64) -> Vec<u8> {
    let mut nv12 = vec![128u8; width * height * 3 / 2];
    for y in 0..height {
      for x in 0..width {
        nv12[y * width + x] = ((x + y + index as usize * 4) % 220 + 16) as u8;
      }
    }
    nv12
  }

  /// `frames` fixture pictures encoded by the platform's encoder: its headers and packets.
  #[cfg(target_os = "macos")]
  pub(crate) fn encode(
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
  ) -> (Vec<u8>, Vec<EncodedPacket>) {
    let (w, h) = (width as usize, height as usize);
    crate::macos::encoder::tests::encode(
      width,
      height,
      fps,
      (0..frames).map(|index| picture(w, h, index)),
    )
  }

  /// `frames` fixture pictures encoded by the platform's encoder: its headers and packets.
  #[cfg(target_os = "linux")]
  pub(crate) fn encode(
    width: u32,
    height: u32,
    fps: u32,
    frames: u64,
  ) -> (Vec<u8>, Vec<EncodedPacket>) {
    use crate::{linux::x264::X264, types::Track};
    let mut encoder = X264::open(width, height, fps, 26, 26, "veryfast").expect("open");
    let headers = encoder.headers().expect("headers");
    let period = 10_000_000 / u64::from(fps);
    let keyint = u64::from(crate::types::keyframe_interval(fps));
    let mut packets = Vec::new();
    let mut collect = |frame: crate::linux::x264::Frame| {
      packets.push(EncodedPacket {
        track: Track::Video,
        pts: frame.pts,
        dts: frame.pts,
        duration: period,
        keyframe: frame.keyframe,
        data: frame.data,
      })
    };
    let (w, h) = (width as usize, height as usize);
    for index in 0..frames {
      let nv12 = picture(w, h, index);
      let pts = (index * period) as i64;
      if let Some(frame) = encoder
        .encode(&nv12, w, pts, index % keyint == 0)
        .expect("encode")
      {
        collect(frame);
      }
    }
    while let Some(frame) = encoder.flush().expect("flush") {
      collect(frame);
    }
    (headers, packets)
  }

  #[test]
  fn nal_units_split_on_both_start_code_lengths() {
    let stream = [
      0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
    ];
    assert_eq!(
      nal_units(&stream),
      vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]
    );
  }

  #[test]
  fn a_recording_passes_the_engines_stop_check() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("recording.mp4");
    let fps = 30;
    let (headers, packets) = encode(160, 90, fps, 95);
    let count = packets.len() as u64;
    let mut writer = Mp4Writer::create(&path, 160, 90, &headers, None).expect("create");
    for packet in packets {
      writer.push(packet).expect("push");
    }
    assert_eq!(writer.samples(), count);
    // The stop cut lands half a frame after the last frame's own end.
    let cut = count * 10_000_000 / u64::from(fps) + 10_000_000 / u64::from(fps) / 2;
    writer.finish(Some(cut)).expect("finish");
    crate::interop::realign(&path, || Ok(())).expect("realign");
    let check = crate::recovery::inspect(&path).expect("inspect");
    assert_eq!(check.chunk_straddles, 0);
    assert!(check.fragments >= 4, "a fragment closes each second");
    check
      .validate_recording(0, fps, cut)
      .expect("recording contract");
    check
      .validate_packet_counts(count, &[])
      .expect("packet counts");
    assert_eq!(
      check.track_media[0].end_100ns, cut,
      "last sample reaches the cut"
    );
  }

  #[test]
  fn out_of_order_or_late_starting_video_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let (headers, packets) = encode(64, 48, 30, 3);
    let mut writer =
      Mp4Writer::create(&directory.path().join("a.mp4"), 64, 48, &headers, None).expect("create");
    writer
      .push(packets[1].clone())
      .expect_err("first packet starts at zero");
    writer.push(packets[0].clone()).expect("first");
    writer
      .push(packets[0].clone())
      .expect_err("timestamps increase");
    assert!(Mp4Writer::create(&directory.path().join("a.mp4"), 64, 48, &headers, None).is_err());
  }

  /// Writes a sample file for an independent decoder check (`ffprobe`), when asked to.
  #[test]
  #[ignore = "writes FLINCH_MP4_SAMPLE for an external decoder check"]
  fn sample_file_for_external_inspection() {
    let path = std::env::var("FLINCH_MP4_SAMPLE").expect("FLINCH_MP4_SAMPLE");
    let (headers, packets) = encode(320, 240, 30, 300);
    let count = packets.len() as u64;
    let mut writer = Mp4Writer::create(Path::new(&path), 320, 240, &headers, None).expect("create");
    for packet in packets {
      writer.push(packet).expect("push");
    }
    writer
      .finish(Some(count * 10_000_000 / 30))
      .expect("finish");
  }
}
