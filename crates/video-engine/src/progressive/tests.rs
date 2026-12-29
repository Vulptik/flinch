#![allow(clippy::expect_used)] // Test fixtures only; production remains deny.
use super::*;
use crate::recovery::{Inspection, inspect as structure, inspect_timeline, recover};
use std::path::PathBuf;

fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
  atom(kind, payload).expect("fixture box")
}
fn words(values: &[u32]) -> Vec<u8> {
  values
    .iter()
    .flat_map(|value| value.to_be_bytes())
    .collect()
}
fn trak(id: u32, scale: u32, handler: &[u8; 4], codec: &[u8; 4], edts: &[u8]) -> Vec<u8> {
  let tkhd = words(&[7, 0, 0, id, 0, 0, 0, 0]);
  let hdlr = [&[0; 8][..], handler].concat();
  let stsd = [words(&[0, 1]), boxed(codec, &[9; 8])].concat();
  let stbl = [boxed(b"stsd", &stsd), boxed(b"stts", &[0; 8])].concat();
  let mdia = [
    boxed(b"mdhd", &words(&[0, 0, 0, scale, 0, 0])),
    boxed(b"hdlr", &hdlr),
    boxed(b"minf", &boxed(b"stbl", &stbl)),
  ]
  .concat();
  boxed(
    b"trak",
    &[&boxed(b"tkhd", &tkhd)[..], edts, &boxed(b"mdia", &mdia)].concat(),
  )
}
/// One track's part of a fragment, its first sample a keyframe and the others not.
/// `samples` are `(duration, size, composition offset)`.
fn traf(id: u32, time: u32, offset: u32, samples: &[(u32, u32, i32)]) -> Vec<u8> {
  let mut trun = words(&[0x0100_0b05, samples.len() as u32, offset, 0]);
  for (duration, size, composition) in samples {
    trun.extend(words(&[*duration, *size, *composition as u32]));
  }
  boxed(
    b"traf",
    &[
      // Default sample flags, after a base offset taken from the `moof`.
      boxed(b"tfhd", &words(&[0x0002_0020, id, NOT_SYNC])),
      boxed(b"tfdt", &words(&[0, time])),
      boxed(b"trun", &trun),
    ]
    .concat(),
  )
}
fn fragment(video: (u32, &[(u32, u32, i32)]), audio: (u32, &[(u32, u32, i32)])) -> Vec<u8> {
  let size = |samples: &[(u32, u32, i32)]| samples.iter().map(|s| s.1).sum::<u32>();
  let build = |moof: u32| {
    boxed(
      b"moof",
      &[
        traf(1, video.0, moof + 8, video.1),
        traf(2, audio.0, moof + 8 + size(video.1), audio.1),
      ]
      .concat(),
    )
  };
  let moof = build(build(0).len() as u32);
  let media = [
    vec![b'v'; size(video.1) as usize],
    vec![b'a'; size(audio.1) as usize],
  ]
  .concat();
  [moof, boxed(b"mdat", &media)].concat()
}
/// Video that skips a slot between fragments and audio that starts late behind an edit of
/// unknown length, as the engine's own writer leaves for the encoder's priming samples.
fn recording() -> Vec<u8> {
  let edts = boxed(
    b"edts",
    &boxed(b"elst", &words(&[0, 1, 0, 1024, 0x0001_0000])),
  );
  let trex = |id| boxed(b"trex", &words(&[0, id, 1, 0, 0, 0]));
  let moov = [
    boxed(b"mvhd", &words(&[0, 0, 0, 1000, 0, 0])),
    trak(1, 60, b"vide", b"avc1", &[]),
    trak(2, 48_000, b"soun", b"mp4a", &edts),
    boxed(b"mvex", &[trex(1), trex(2)].concat()),
  ]
  .concat();
  [
    boxed(b"ftyp", b"isom0000"),
    boxed(b"pdin", &[0; 12]),
    boxed(b"moov", &moov),
    fragment(
      (0, &[(1, 5, 1), (1, 3, 0)]),
      (480, &[(1024, 4, 0), (1024, 6, 0)]),
    ),
    fragment((3, &[(1, 7, 0)]), (2528, &[(1024, 2, 0)])),
  ]
  .concat()
}
struct Fixture {
  _directory: tempfile::TempDir,
  path: PathBuf,
}
fn fixture(bytes: &[u8]) -> Fixture {
  let directory = tempfile::tempdir().expect("directory");
  let path = directory.path().join("recording.mp4");
  std::fs::write(&path, bytes).expect("fixture");
  Fixture {
    _directory: directory,
    path,
  }
}
fn top_level(path: &Path) -> Vec<[u8; 4]> {
  let mut file = File::open(path).expect("open");
  let length = file.metadata().expect("size").len();
  let mut at = 0;
  let mut kinds = Vec::new();
  while let Some(header) = recovery::header(&mut file, at, length).expect("header") {
    at += header.size;
    kinds.push(header.kind);
  }
  assert_eq!(at, length, "boxes cover the file");
  kinds
}
/// The payload of `kind` in track `index` of a finished file.
fn sample_table(bytes: &[u8], index: usize, kind: &[u8; 4]) -> Option<Vec<u8>> {
  let moov = bytes.windows(4).rposition(|w| w == b"moov").expect("moov");
  let traks: Vec<&[u8]> = children(&bytes[moov + 4..])
    .expect("movie")
    .into_iter()
    .filter(|(kind, _)| kind == b"trak")
    .map(|(_, data)| data)
    .collect();
  let mdia = child(traks[index], b"mdia").expect("mdia");
  let stbl = child(child(mdia, b"minf").expect("minf"), b"stbl").expect("stbl");
  child(stbl, kind).ok().map(<[u8]>::to_vec)
}
fn tracks(report: &Inspection) -> Vec<(u32, u64, Vec<u64>)> {
  report
    .track_media
    .iter()
    .map(|t| (t.id, t.samples, t.sample_starts.clone()))
    .collect()
}

#[test]
fn a_finished_recording_is_one_movie_with_every_sample_where_and_when_it_was() {
  // Regression: recordings were saved in fragments, which iPhones refused to play.
  let original = recording();
  let file = fixture(&original);
  let before = inspect_timeline(&file.path).expect("fragmented");
  assert!(finish(&file.path).expect("finish"));

  assert_eq!(top_level(&file.path), [*b"ftyp", *b"mdat", *b"moov"]);
  let after = inspect_timeline(&file.path).expect("finished");
  assert_eq!(tracks(&after), tracks(&before));
  assert_eq!(after.track_media[0].sample_starts, [1, 1, 3]);
  assert_eq!(after.track_media[1].sample_starts, [480, 1504, 2528]);
  assert_eq!(after.duration_100ns, before.duration_100ns);
  assert_eq!((after.fragments, after.truncated), (0, false));

  let bytes = std::fs::read(&file.path).expect("read");
  // Only the new header differs from the recording; no media moved.
  assert_eq!(bytes[..16], original[..16]);
  assert_eq!(bytes[32..original.len()], original[32..]);
  assert!(!bytes[original.len()..].windows(4).any(|w| w == b"mvex"));
  let table = |track, kind| sample_table(&bytes, track, kind);
  // The second picture is held over the skipped slot; keyframes open each fragment.
  assert_eq!(table(0, b"stts"), Some(words(&[0, 3, 1, 1, 1, 2, 1, 1])));
  assert_eq!(table(0, b"stss"), Some(words(&[0, 2, 1, 3])));
  assert_eq!(table(0, b"stsz"), Some(words(&[0, 0, 3, 5, 3, 7])));
  assert_eq!(table(0, b"stsc"), Some(words(&[0, 2, 1, 2, 1, 2, 1, 1])));
  assert!(table(0, b"ctts").is_some());
  assert!(table(1, b"ctts").is_none());
  for (track, byte) in [(0, b'v'), (1, b'a')] {
    let chunks = table(track, b"co64").expect("chunks");
    for chunk in chunks[8..].chunks(8) {
      let at = u64_at(chunk, 0).expect("offset") as usize;
      assert_eq!(bytes[at], byte, "track {track} at {at}");
    }
  }
  let edits_at = bytes.windows(4).rposition(|w| w == b"elst").expect("edits") - 4;
  assert_eq!(
    edits(&bytes[edits_at..edits_at + 56]).expect("edits"),
    // 480 ticks of waiting, then what is left once the priming samples are skipped.
    [(10, -1), (42, 1024)]
  );
}

#[test]
fn finishing_twice_changes_nothing() {
  let file = fixture(&recording());
  assert!(finish(&file.path).expect("first"));
  let once = std::fs::read(&file.path).expect("read");
  assert!(!finish(&file.path).expect("second"));
  assert_eq!(std::fs::read(&file.path).expect("read"), once);
}

#[test]
fn a_crash_at_any_point_leaves_a_recoverable_recording() {
  let original = recording();
  let file = fixture(&original);
  let expected = structure(&file.path).expect("fragmented").track_media;
  finish(&file.path).expect("finish");
  let finished = std::fs::read(&file.path).expect("read");
  let samples =
    |report: &Inspection| -> Vec<u64> { report.track_media.iter().map(|t| t.samples).collect() };
  let expected: Vec<u64> = expected.iter().map(|t| t.samples).collect();
  // Cut short while the index is written, with the old header still in place.
  for end in original.len()..=finished.len() {
    let bytes = [&original[..], &finished[original.len()..end]].concat();
    let torn = fixture(&bytes);
    let output = torn.path.with_file_name("recovered.mp4");
    assert_eq!(
      samples(&recover(&torn.path, &output).expect("torn")),
      expected
    );
    assert_eq!(std::fs::read(&output).expect("read"), original, "at {end}");
    assert!(finish(&output).expect("finish recovered"));
  }
  // Finished, but never moved into place.
  let output = file.path.with_file_name("recovered.mp4");
  assert_eq!(
    samples(&recover(&file.path, &output).expect("finished")),
    expected
  );
  assert_eq!(std::fs::read(&output).expect("read"), finished);
}

#[test]
fn a_recording_that_cannot_be_indexed_is_left_untouched() {
  let good = recording();
  let without = |kind: &[u8; 4]| {
    let mut bytes = good.clone();
    let at = bytes.windows(4).position(|w| w == kind).expect("box");
    bytes[at..at + 4].copy_from_slice(b"skip");
    bytes
  };
  let mut torn = good.clone();
  torn.extend(words(&[100]));
  torn.extend(b"moof");
  let cases = [
    ("no movie header", without(b"mvhd")),
    ("no sample description", without(b"stsd")),
    ("no media", good[..24].to_vec()),
    ("torn tail", torn),
    ("not an MP4", b"{\"frames\":300,\"media\":1}".to_vec()),
    ("empty", Vec::new()),
  ];
  for (name, bytes) in cases {
    let file = fixture(&bytes);
    assert!(finish(&file.path).is_err(), "{name}");
    assert_eq!(std::fs::read(&file.path).expect("read"), bytes, "{name}");
  }
  assert!(finish(Path::new("missing/recording.mp4")).is_err());
}

#[test]
fn a_damaged_index_is_refused_and_never_overstates_media() {
  let file = fixture(&recording());
  finish(&file.path).expect("finish");
  let good = std::fs::read(&file.path).expect("read");
  let samples: u64 = 6;
  let start = recording().len();
  let damaged = fixture(&good);
  for at in start..good.len() {
    for value in [0, 0xff] {
      let mut bytes = good.clone();
      bytes[at] = value;
      std::fs::write(&damaged.path, &bytes).expect("damage");
      if let Ok(report) = inspect_timeline(&damaged.path) {
        let found: u64 = report.track_media.iter().map(|t| t.samples).sum();
        assert!(found <= samples, "byte {at}");
      }
    }
    std::fs::write(&damaged.path, &good[..at]).expect("truncate");
    assert!(structure(&damaged.path).is_err(), "cut at {at}");
  }
}

#[cfg(windows)]
#[test]
fn windows_decodes_every_frame_of_a_finished_recording() {
  let _com = crate::windows::Apartment::new().expect("COM");
  let _mf = crate::windows::MediaRuntime::new().expect("MF");
  let directory = tempfile::tempdir().expect("directory");
  let path = directory.path().join("finished.mp4");
  crate::windows::mux::write_fixture(
    &path,
    crate::windows::fixtures::media_sized(3, 512, 64),
    512,
    64,
  );
  assert!(finish(&path).expect("finish"));
  let report = crate::windows::verify::verify(&path, true).expect("decoded");
  assert_eq!(report.video_frames, 180);
  assert_eq!(report.numbered_frames_checked, 180);
}
