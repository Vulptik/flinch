//! Turns a finished fragmented recording into an ordinary MP4, in place.
//!
//! Recordings are written in fragments so a crash loses only the last one, but some players,
//! Apple's Photos and Messages among them, expect one index for the whole file. [`finish`]
//! appends that index (`moov`) and then turns everything between `ftyp` and it into a single
//! `mdat` by overwriting 16 bytes. No media moves, so the cost follows the number of samples and
//! not the size of the file.
//!
//! Until those 16 bytes are written the file is still the fragmented recording with an unknown
//! box at its end, which [`crate::recovery`] recovers in full; afterwards it is complete.
use crate::recovery::{self, Header, Sample, TrackMedia, children, u32_at, u64_at};
use crate::{EngineError, ErrorKind, Result, time};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Most index bytes read back: every sample an inspection keeps, with room for its timing.
const MAX_INDEX: u64 = 64 * 1024 * 1024;
/// A `mdat` header with a 64-bit size.
const MEDIA_HEADER: usize = 16;
/// Set in a sample's flags when it needs earlier samples to decode.
const NOT_SYNC: u32 = 0x0001_0000;

fn invalid(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::Io, "mp4 index", reason)
}
fn io(stage: &'static str) -> impl Fn(std::io::Error) -> EngineError {
  move |error| EngineError::io(stage, error)
}
fn atom(kind: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>> {
  let size = u32::try_from(payload.len() + 8).map_err(|_| invalid("Index box is too large"))?;
  let mut out = Vec::with_capacity(payload.len() + 8);
  out.extend_from_slice(&size.to_be_bytes());
  out.extend_from_slice(kind);
  out.extend_from_slice(payload);
  Ok(out)
}
fn count(length: usize) -> Result<[u8; 4]> {
  u32::try_from(length)
    .map(u32::to_be_bytes)
    .map_err(|_| invalid("Too many index entries"))
}
/// Adds one sample to run-length encoded `(samples, value)` pairs.
fn extend<T: PartialEq>(runs: &mut Vec<(u32, T)>, value: T) {
  match runs.last_mut() {
    Some((samples, last)) if *last == value => *samples += 1,
    _ => runs.push((1, value)),
  }
}

/// One track's samples, as the tables of its `stbl` hold them.
#[derive(Default)]
struct Table {
  /// Decode time of the first sample and end of the last, in the track's ticks.
  first: u64,
  end: u64,
  durations: Vec<(u32, u32)>,
  compositions: Vec<(u32, i32)>,
  sizes: Vec<u32>,
  /// One-based numbers of the samples that decode on their own.
  sync: Vec<u32>,
  /// File offset and sample count of each contiguous run.
  chunks: Vec<(u64, u32)>,
  chunk_end: u64,
}
impl Table {
  fn push(&mut self, sample: &Sample) -> Result<()> {
    if self.sizes.is_empty() {
      self.first = sample.time;
    } else if sample.time > self.end {
      // An index has no gaps: the sample before one lasts until the next begins.
      let gap =
        u32::try_from(sample.time - self.end).map_err(|_| invalid("Gap between samples"))?;
      let (samples, duration) = self
        .durations
        .pop()
        .ok_or_else(|| invalid("Sample without a duration"))?;
      if samples > 1 {
        self.durations.push((samples - 1, duration));
      }
      let held = duration
        .checked_add(gap)
        .ok_or_else(|| invalid("Gap between samples"))?;
      extend(&mut self.durations, held);
    }
    extend(&mut self.durations, sample.duration);
    let composition =
      i32::try_from(sample.composition).map_err(|_| invalid("Composition offset"))?;
    extend(&mut self.compositions, composition);
    self.sizes.push(sample.size);
    if sample.flags & NOT_SYNC == 0 {
      self.sync.push(u32::from_be_bytes(count(self.sizes.len())?));
    }
    match self.chunks.last_mut() {
      Some((_, samples)) if self.chunk_end == sample.offset => *samples += 1,
      _ => self.chunks.push((sample.offset, 1)),
    }
    self.chunk_end = sample.offset + u64::from(sample.size);
    self.end = sample.time + u64::from(sample.duration);
    Ok(())
  }
  /// The sample table: the recording's own `stsd`, then where and when every sample is.
  fn boxes(&self, description: &[u8]) -> Result<Vec<u8>> {
    let mut out = atom(b"stsd", description)?;
    let mut stts = vec![0; 4];
    stts.extend(count(self.durations.len())?);
    for (samples, duration) in &self.durations {
      stts.extend(samples.to_be_bytes());
      stts.extend(duration.to_be_bytes());
    }
    out.extend(atom(b"stts", &stts)?);
    if self.compositions.iter().any(|(_, offset)| *offset != 0) {
      // Version 1 offsets are signed.
      let mut ctts = vec![1, 0, 0, 0];
      ctts.extend(count(self.compositions.len())?);
      for (samples, offset) in &self.compositions {
        ctts.extend(samples.to_be_bytes());
        ctts.extend(offset.to_be_bytes());
      }
      out.extend(atom(b"ctts", &ctts)?);
    }
    // Without this box every sample decodes on its own.
    if self.sync.len() != self.sizes.len() {
      let mut stss = vec![0; 4];
      stss.extend(count(self.sync.len())?);
      for number in &self.sync {
        stss.extend(number.to_be_bytes());
      }
      out.extend(atom(b"stss", &stss)?);
    }
    let mut runs: Vec<(u32, u32)> = Vec::new();
    let mut offsets = vec![0; 4];
    offsets.extend(count(self.chunks.len())?);
    for (number, (offset, samples)) in (1u32..).zip(&self.chunks) {
      if runs.last().is_none_or(|(_, last)| last != samples) {
        runs.push((number, *samples));
      }
      offsets.extend(offset.to_be_bytes());
    }
    let mut stsc = vec![0; 4];
    stsc.extend(count(runs.len())?);
    for (first, samples) in runs {
      stsc.extend(first.to_be_bytes());
      stsc.extend(samples.to_be_bytes());
      stsc.extend(1u32.to_be_bytes());
    }
    out.extend(atom(b"stsc", &stsc)?);
    let mut stsz = vec![0; 8];
    stsz.extend(count(self.sizes.len())?);
    for size in &self.sizes {
      stsz.extend(size.to_be_bytes());
    }
    out.extend(atom(b"stsz", &stsz)?);
    out.extend(atom(b"co64", &offsets)?);
    Ok(out)
  }
}

/// Writes `duration` into a header box whose 32-bit form keeps it at `narrow` and whose 64-bit
/// form (version 1) keeps it at `wide`.
fn set_duration(data: &[u8], narrow: usize, wide: usize, duration: u64) -> Result<Vec<u8>> {
  let mut out = data.to_vec();
  let (at, value) = if data.first() == Some(&1) {
    (wide, duration.to_be_bytes().to_vec())
  } else {
    let duration = u32::try_from(duration).map_err(|_| invalid("Recording is too long"))?;
    (narrow, duration.to_be_bytes().to_vec())
  };
  out
    .get_mut(at..at + value.len())
    .ok_or_else(|| invalid("Truncated header"))?
    .copy_from_slice(&value);
  Ok(out)
}
/// Ticks per second of an `mvhd` or `mdhd`.
fn timescale(data: &[u8]) -> Result<u64> {
  let scale = u32_at(data, if data.first() == Some(&1) { 20 } else { 12 })?;
  if scale == 0 {
    return Err(invalid("No timebase"));
  }
  Ok(u64::from(scale))
}
fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8]> {
  children(data)?
    .into_iter()
    .find(|(found, _)| found == kind)
    .map(|(_, data)| data)
    .ok_or_else(|| invalid(format!("No {} box", String::from_utf8_lossy(kind))))
}
fn track_id(trak: &[u8]) -> Result<u32> {
  let tkhd = child(trak, b"tkhd")?;
  u32_at(tkhd, if tkhd.first() == Some(&1) { 20 } else { 12 })
}
/// The edits of an `edts` as `(duration in movie ticks, media time or -1 for a wait)`.
fn edits(edts: &[u8]) -> Result<Vec<(u64, i64)>> {
  let elst = child(edts, b"elst")?;
  let wide = elst.first() == Some(&1);
  let size = if wide { 20 } else { 12 };
  let entries = u32_at(elst, 4)? as usize;
  if entries.checked_mul(size).and_then(|n| n.checked_add(8)) != Some(elst.len()) {
    return Err(invalid("Edit list extent"));
  }
  (0..entries)
    .map(|index| {
      let at = 8 + index * size;
      Ok(if wide {
        (u64_at(elst, at)?, u64_at(elst, at + 8)? as i64)
      } else {
        (
          u64::from(u32_at(elst, at)?),
          i64::from(u32_at(elst, at + 4)? as i32),
        )
      })
    })
    .collect()
}

/// One track with its full index. Returns the box and its duration in movie ticks.
fn track(trak: &[u8], table: &Table, movie_scale: u64) -> Result<(Vec<u8>, u64)> {
  let mdia = child(trak, b"mdia")?;
  let scale = timescale(child(mdia, b"mdhd")?)?;
  let media = table.end - table.first;
  // The engine's audio skips the encoder's priming samples with one edit of unknown length.
  let existing = match children(trak)?.iter().find(|(kind, _)| kind == b"edts") {
    Some((_, edts)) => Some(edits(edts)?),
    None => None,
  };
  let skipped = match existing.as_deref() {
    None => 0,
    Some([(_, skipped)]) => u64::try_from(*skipped).map_err(|_| invalid("Unexpected edit"))?,
    Some(_) => return Err(invalid("Unexpected edits")),
  };
  let shown = media
    .checked_sub(skipped)
    .ok_or_else(|| invalid("Edit skips the whole track"))?;
  let wait = time::scale(table.first, movie_scale, scale)?;
  let shown = time::scale(shown, movie_scale, scale)?;
  let duration = wait
    .checked_add(shown)
    .ok_or_else(|| invalid("Track duration overflow"))?;
  let edts = if existing.is_some() || wait > 0 {
    let mut list = Vec::new();
    if wait > 0 {
      list.push((wait, -1i64));
    }
    list.push((shown, skipped as i64));
    let mut elst = vec![1, 0, 0, 0];
    elst.extend(count(list.len())?);
    for (duration, from) in list {
      elst.extend(duration.to_be_bytes());
      elst.extend(from.to_be_bytes());
      elst.extend(0x0001_0000u32.to_be_bytes()); // rate 1.0
    }
    Some(atom(b"edts", &atom(b"elst", &elst)?)?)
  } else {
    None
  };

  let mut media_boxes = Vec::new();
  for (kind, data) in children(mdia)? {
    media_boxes.extend(match &kind {
      b"mdhd" => atom(&kind, &set_duration(data, 16, 24, media)?)?,
      b"minf" => {
        let mut minf = Vec::new();
        for (kind, data) in children(data)? {
          minf.extend(if &kind == b"stbl" {
            atom(&kind, &table.boxes(child(data, b"stsd")?)?)?
          } else {
            atom(&kind, data)?
          });
        }
        atom(&kind, &minf)?
      },
      _ => atom(&kind, data)?,
    });
  }
  let mut out = Vec::new();
  for (kind, data) in children(trak)? {
    match &kind {
      b"tkhd" => {
        out.extend(atom(&kind, &set_duration(data, 20, 28, duration)?)?);
        // The edit list belongs between the track's header and its media.
        out.extend(edts.iter().flatten());
      },
      b"edts" => {},
      b"mdia" => out.extend(atom(&kind, &media_boxes)?),
      _ => out.extend(atom(&kind, data)?),
    }
  }
  Ok((atom(b"trak", &out)?, duration))
}

/// The payload of a `moov` that indexes every sample, from the fragmented recording's own.
fn index(movie: &[u8], tables: &BTreeMap<u32, Table>) -> Result<Vec<u8>> {
  let header = child(movie, b"mvhd")?;
  let scale = timescale(header)?;
  let mut longest = 0;
  let mut rest = Vec::new();
  for (kind, data) in children(movie)? {
    match &kind {
      // The first announces fragments, which the finished file no longer has.
      b"mvex" | b"mvhd" => {},
      b"trak" => {
        let table = tables
          .get(&track_id(data)?)
          .ok_or_else(|| invalid("Track without samples"))?;
        let (trak, duration) = track(data, table, scale)?;
        longest = longest.max(duration);
        rest.extend(trak);
      },
      _ => rest.extend(atom(&kind, data)?),
    }
  }
  let mut out = atom(b"mvhd", &set_duration(header, 16, 24, longest)?)?;
  out.extend(rest);
  Ok(out)
}

/// Tracks of a finished file as its index describes them, every sample checked to lie in
/// `media` (file offsets of the `mdat` payload). `timeline` keeps the sample starts.
fn indexed(movie: &[u8], media: (u64, u64), timeline: bool) -> Result<Vec<TrackMedia>> {
  let movie_scale = timescale(child(movie, b"mvhd")?)?;
  let mut tracks = recovery::movie(movie)?;
  let mut budget = recovery::MAX_TIMELINE_SAMPLES;
  let mut out = Vec::new();
  for (kind, trak) in children(movie)? {
    if &kind != b"trak" {
      continue;
    }
    let id = track_id(trak)?;
    let info = tracks
      .remove(&id)
      .ok_or_else(|| invalid("Unknown indexed track"))?;
    let scale = u64::from(info.scale);
    let mut start = 0;
    if let Some((_, edts)) = children(trak)?.iter().find(|(kind, _)| kind == b"edts")
      && let Some((wait, -1)) = edits(edts)?.first()
    {
      start = time::scale(*wait, scale, movie_scale)?;
    }
    let stbl = child(child(child(trak, b"mdia")?, b"minf")?, b"stbl")?;
    let table = |kind: &[u8; 4], entry: usize, at: usize| -> Result<(&[u8], usize)> {
      let data = child(stbl, kind)?;
      let entries = u32_at(data, at)? as usize;
      if entries
        .checked_mul(entry)
        .and_then(|n| n.checked_add(at + 4))
        != Some(data.len())
      {
        return Err(invalid("Index table extent"));
      }
      Ok((&data[at + 4..], entries))
    };
    // A uniform size is never written, so the sizes always have a table of their own.
    let (sizes, samples) = table(b"stsz", 4, 8)?;
    budget = budget
      .checked_sub(samples)
      .filter(|_| samples > 0)
      .ok_or_else(|| invalid("Indexed sample count"))?;

    let (chunks, chunk_count) = table(b"co64", 8, 4)?;
    let (runs, run_count) = table(b"stsc", 12, 4)?;
    let mut run = 0;
    let mut sample = 0;
    for chunk in 0..chunk_count {
      while run + 1 < run_count && u32_at(runs, (run + 1) * 12)? as usize <= chunk + 1 {
        run += 1;
      }
      let mut at = u64_at(chunks, chunk * 8)?;
      if at < media.0 {
        return Err(invalid("Indexed sample precedes the media"));
      }
      let held = u32_at(runs, run * 12 + 4)? as usize;
      if held > samples - sample {
        return Err(invalid("Chunks hold more samples than the track"));
      }
      for _ in 0..held {
        let size = u32_at(sizes, sample * 4)?;
        at = at
          .checked_add(u64::from(size))
          .filter(|end| size > 0 && *end <= media.1)
          .ok_or_else(|| invalid("Indexed sample is empty or beyond the media"))?;
        sample += 1;
      }
    }
    if sample != samples {
      return Err(invalid("Chunks hold fewer samples than the track"));
    }

    let mut decode = Vec::new();
    let mut end = start;
    let mut dated = 0usize;
    let (durations, entries) = table(b"stts", 8, 4)?;
    for entry in 0..entries {
      let held = u32_at(durations, entry * 8)? as usize;
      let duration = u64::from(u32_at(durations, entry * 8 + 4)?);
      if duration == 0 || held > samples - dated {
        return Err(invalid("Indexed sample durations"));
      }
      dated += held;
      if timeline {
        decode.extend((0..held as u64).map(|index| end + index * duration));
      }
      end = (held as u64)
        .checked_mul(duration)
        .and_then(|span| end.checked_add(span))
        .ok_or_else(|| invalid("Indexed time overflow"))?;
    }
    if dated != samples {
      return Err(invalid("Samples without a duration"));
    }
    if timeline && children(stbl)?.iter().any(|(kind, _)| kind == b"ctts") {
      let (offsets, entries) = table(b"ctts", 8, 4)?;
      let mut shifted = decode.iter_mut();
      for entry in 0..entries {
        let offset = i64::from(u32_at(offsets, entry * 8 + 4)? as i32);
        for _ in 0..u32_at(offsets, entry * 8)? {
          let start = shifted
            .next()
            .ok_or_else(|| invalid("More composition offsets than samples"))?;
          *start = start
            .checked_add_signed(offset)
            .ok_or_else(|| invalid("Indexed time overflow"))?;
        }
      }
    }
    out.push(TrackMedia {
      id,
      handler: info.handler,
      codec: info.codec,
      samples: samples as u64,
      start_100ns: Some(time::scale(start, time::SECOND, scale)?),
      end_100ns: time::scale(end, time::SECOND, scale)?,
      timescale: info.scale,
      sample_starts: decode,
    });
  }
  out.sort_by_key(|track| track.id);
  Ok(out)
}

/// The tracks of a file [`finish`] completed, whose `mdat` is `media`.
pub(crate) fn inspect(
  file: &mut File,
  media: Header,
  length: u64,
  timeline: bool,
) -> Result<Vec<TrackMedia>> {
  let end = media.start + media.size;
  let movie = recovery::header(file, end, length)?
    .filter(|header| &header.kind == b"moov" && header.start + header.size == length)
    .ok_or_else(|| invalid("Media without an index at the end of the file"))?;
  let bytes = recovery::metadata_within(file, movie, MAX_INDEX)?;
  indexed(&bytes, (media.start + media.header, end), timeline)
}

/// The finished file's index must describe exactly the samples its fragments did.
fn same_media(before: &[TrackMedia], after: &[TrackMedia]) -> bool {
  before.len() == after.len()
    && before.iter().zip(after).all(|(before, after)| {
      // A track that starts late waits in movie ticks, a millisecond at the coarsest.
      let late = |a: u64, b: u64| a.abs_diff(b) <= u64::from(before.timescale).div_ceil(1000);
      before.id == after.id
        && before.codec == after.codec
        && before.samples == after.samples
        && before.end_100ns.abs_diff(after.end_100ns) <= 10_001
        && before.sample_starts.len() == after.sample_starts.len()
        && before
          .sample_starts
          .iter()
          .zip(&after.sample_starts)
          .all(|(a, b)| late(*a, *b))
    })
}

/// Turns the complete fragmented recording at `path` into an ordinary MP4. Returns false when it
/// already is one. On an error the recording is left, or put back, as it was.
pub fn finish(path: &Path) -> Result<bool> {
  let mut file = OpenOptions::new()
    .read(true)
    .write(true)
    .open(path)
    .map_err(io("mp4 index open"))?;
  let length = file.metadata().map_err(io("mp4 index size"))?.len();
  let first = recovery::header(&mut file, 0, length)?
    .filter(|header| &header.kind == b"ftyp")
    .ok_or_else(|| invalid("Not an MP4"))?;
  let media = first.size;
  let next = recovery::header(&mut file, media, length)?.ok_or_else(|| invalid("Empty MP4"))?;
  let before = recovery::inspect_timeline(path)?;
  if before.truncated {
    return Err(invalid("Recording has an incomplete fragment"));
  }
  if &next.kind == b"mdat" {
    return Ok(false);
  }

  let mut movie = None;
  let mut tracks = BTreeMap::new();
  let mut tables: BTreeMap<u32, Table> = BTreeMap::new();
  let mut at = media;
  while at < length {
    let header =
      recovery::header(&mut file, at, length)?.ok_or_else(|| invalid("Incomplete box"))?;
    at += header.size;
    match &header.kind {
      b"moov" => {
        let bytes = recovery::metadata(&mut file, header)?;
        tracks = recovery::movie(&bytes)?;
        movie = Some(bytes);
      },
      b"moof" => {
        let data = recovery::header(&mut file, at, length)?
          .ok_or_else(|| invalid("Fragment without media"))?;
        at += data.size;
        let bytes = recovery::metadata(&mut file, header)?;
        let times = recovery::fragment(&bytes, &mut tracks, header.start, data, true)?;
        for sample in &times.samples {
          tables.entry(sample.track).or_default().push(sample)?;
        }
      },
      _ => {},
    }
  }
  let movie = movie.ok_or_else(|| invalid("No movie header"))?;
  let index = index(&movie, &tables)?;
  let payload = media + MEDIA_HEADER as u64;
  if index.len() as u64 > MAX_INDEX || payload > length {
    return Err(invalid("Index does not fit"));
  }
  // Read back as any player would, before a byte of the recording changes.
  if !same_media(
    &before.track_media,
    &indexed(&index, (payload, length), true)?,
  ) {
    return Err(invalid("Index does not match the recording"));
  }
  replace(&mut file, media, length, &atom(b"moov", &index)?)?;
  Ok(true)
}

/// Appends `index` at `length`, then makes everything from `media` to it one `mdat`.
fn replace(file: &mut File, media: u64, length: u64, index: &[u8]) -> Result<()> {
  let mut original = [0u8; MEDIA_HEADER];
  file
    .seek(SeekFrom::Start(media))
    .and_then(|_| file.read_exact(&mut original))
    .map_err(io("mp4 index read"))?;
  let mut header = [0u8; MEDIA_HEADER];
  header[..4].copy_from_slice(&1u32.to_be_bytes()); // the size follows in 64 bits
  header[4..8].copy_from_slice(b"mdat");
  header[8..].copy_from_slice(&(length - media).to_be_bytes());
  let mut write = |at: u64, bytes: &[u8]| {
    file
      .seek(SeekFrom::Start(at))
      .and_then(|_| file.write_all(bytes))
      .and_then(|_| file.sync_all())
  };
  // The index reaches the disk first: a header without one would hide the recording.
  let written = write(length, index).and_then(|_| write(media, &header));
  let Err(error) = written else {
    return Ok(());
  };
  let restored = write(media, &original)
    .and_then(|_| file.set_len(length))
    .and_then(|_| file.sync_all());
  Err(match restored {
    Ok(()) => EngineError::io("mp4 index write", error),
    Err(restore) => invalid(format!(
      "Write failed: {error}; restoring it failed: {restore}"
    )),
  })
}

#[cfg(test)]
#[path = "progressive/tests.rs"]
mod tests;
