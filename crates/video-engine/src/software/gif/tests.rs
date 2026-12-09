#![allow(clippy::expect_used)] // Test fixtures only; production remains deny.
use super::*;
use crate::gif::Dither;
use crate::software::mp4::Mp4Writer;
use std::path::PathBuf;

const FPS: u32 = 30;
const FRAMES: u64 = 75;
const SIZE: (u32, u32) = (160, 90);
/// FNV-1a of every decoded NV12 picture of the golden recording, in order. Matches FFmpeg's
/// decode of the same stream byte for byte; a decoder update that changes it fails here.
#[cfg(target_os = "linux")]
const GOLDEN: u64 = 0xb1d7_a940_7cc3_a938;

/// A recording from the engine's own x264 and MP4 writer: a moving gradient over 2.5 s, with a
/// keyframe every second.
fn recording(path: &Path) {
  let (headers, packets) = crate::software::mp4::tests::encode(SIZE.0, SIZE.1, FPS, FRAMES);
  let count = packets.len() as u64;
  let mut writer = Mp4Writer::create(path, SIZE.0, SIZE.1, &headers, None).expect("create");
  for packet in packets {
    writer.push(packet).expect("push");
  }
  writer
    .finish(Some(count * 10_000_000 / u64::from(FPS)))
    .expect("finish");
}

/// Every decoded picture, with its container time.
fn decoded(path: &Path) -> Vec<(i64, Vec<u8>)> {
  let mut source = H264Source::open(path).expect("open");
  let mut frames = Vec::new();
  loop {
    let step = source.next().expect("decode");
    if let Some((pts, _, nv12)) = step.sample {
      frames.push((pts, nv12));
    }
    if step.finished {
      return frames;
    }
  }
}

fn fnv(frames: &[(i64, Vec<u8>)]) -> u64 {
  frames
    .iter()
    .flat_map(|(_, nv12)| nv12)
    .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
      (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The golden checksum is x264's output; other encoders make other pictures.
#[test]
#[cfg(target_os = "linux")]
fn the_golden_recording_decodes_to_its_known_pictures_and_times() {
  let directory = tempfile::tempdir().expect("temp dir");
  let path = directory.path().join("golden.mp4");
  recording(&path);
  let frames = decoded(&path);
  assert_eq!(frames.len() as u64, FRAMES);
  let period = 10_000_000 / i64::from(FPS);
  for (index, (pts, nv12)) in frames.iter().enumerate() {
    assert_eq!(*pts, index as i64 * period);
    assert_eq!(nv12.len(), 160 * 90 * 3 / 2);
  }
  assert_eq!(fnv(&frames), GOLDEN, "decoded pictures changed");
}

#[test]
fn a_recording_becomes_a_gif_that_matches_it() {
  let directory = tempfile::tempdir().expect("temp dir");
  let input = directory.path().join("recording.mp4");
  recording(&input);
  let output = directory.path().join("recording.gif");
  let report = encode(
    &input,
    &output,
    GifOptions {
      dither: Dither::Sierra24a,
    },
  )
  .expect("encode");
  assert_eq!((report.width, report.height), (160, 90));
  assert!(report.bytes > 0);
  let quality = fidelity(&input, &output).expect("fidelity");
  assert_eq!(quality.source_frames, FRAMES);
  assert!(quality.mean_psnr_db > 25.0, "{quality:?}");
  assert!(
    encode(
      &input,
      &output,
      GifOptions {
        dither: Dither::Sierra24a,
      },
    )
    .is_err(),
    "no overwrite"
  );
  let leftovers = std::fs::read_dir(directory.path())
    .expect("directory")
    .filter_map(|entry| entry.ok())
    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".partial"))
    .count();
  assert_eq!(leftovers, 0);
}

#[test]
fn pictures_split_at_first_slices_and_keep_their_sei() {
  let unit = |bytes: &[u8]| {
    let mut out = (bytes.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
  };
  // SEI, an IDR in two slices (first_mb 0 then 5), then a P slice: two pictures.
  let media = [
    unit(&[0x06, 0x05, 0x80]),
    unit(&[0x65, 0x88, 0x01]),
    unit(&[0x65, 0x30, 0x02]),
    unit(&[0x41, 0x9a, 0x03]),
  ]
  .concat();
  let mut out = VecDeque::new();
  pictures(&media, 4, &mut out).expect("pictures");
  let start = [0u8, 0, 0, 1];
  assert_eq!(
    out,
    VecDeque::from([
      [
        &start[..],
        &[0x06, 0x05, 0x80],
        &start,
        &[0x65, 0x88, 0x01],
        &start,
        &[0x65, 0x30, 0x02]
      ]
      .concat(),
      [&start[..], &[0x41, 0x9a, 0x03]].concat(),
    ])
  );
  assert!(pictures(&media[..media.len() - 1], 4, &mut VecDeque::new()).is_err());
}

#[test]
fn the_avc_configuration_gives_its_parameter_sets_as_annex_b() {
  let avcc = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 1, 1, 0, 1, 0x68];
  let (length_size, sets) = avc_configuration(&avcc).expect("avcC");
  assert_eq!(length_size, 4);
  assert_eq!(sets, [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68]);
  assert!(avc_configuration(&avcc[..10]).is_err());
}

/// Writes the golden recording and its decoded pictures for an independent decoder check.
#[test]
#[ignore = "writes FLINCH_GIF_GOLDEN/golden.mp4 and golden.nv12 for an FFmpeg comparison"]
fn golden_files_for_external_comparison() {
  let directory = PathBuf::from(std::env::var("FLINCH_GIF_GOLDEN").expect("FLINCH_GIF_GOLDEN"));
  let path = directory.join("golden.mp4");
  recording(&path);
  let frames = decoded(&path);
  let raw: Vec<u8> = frames.iter().flat_map(|(_, nv12)| nv12.clone()).collect();
  std::fs::write(directory.join("golden.nv12"), raw).expect("write");
  eprintln!("GOLDEN = {:#x}", fnv(&frames));
}

#[test]
fn the_parallel_writing_pass_matches_the_one_thread_reference_byte_for_byte() {
  let directory = tempfile::tempdir().expect("temp dir");
  let input = directory.path().join("recording.mp4");
  recording(&input);
  for (index, dither) in [Dither::Bayer { scale: 2 }, Dither::Sierra24a]
    .into_iter()
    .enumerate()
  {
    let reference = directory.path().join(format!("{index}-reference.gif"));
    let expected =
      offline::encode_sequential::<H264Source>(&input, &reference, GifOptions { dither })
        .expect("reference");
    let bytes = std::fs::read(&reference).expect("reference bytes");
    for (workers, memory) in [(1, offline::pipeline::PIPELINE_BYTES), (4, 0)] {
      let output = directory.path().join(format!("{index}-{workers}.gif"));
      let report = offline::encode_tuned::<H264Source>(
        &input,
        &output,
        GifOptions { dither },
        || Ok(()),
        (workers, memory),
      )
      .expect("parallel");
      assert!(
        std::fs::read(&output).expect("parallel bytes") == bytes,
        "{dither:?} on {workers} workers differs from the reference"
      );
      assert_eq!(GifReport { bytes: 0, ..report }, expected, "{dither:?}");
    }
  }
}
