#![allow(clippy::expect_used)] // Test fixtures only; production remains deny.
use super::*;
use crate::gif::Dither;

fn recording(directory: &Path, seconds: u32) -> PathBuf {
  let _com = super::super::Apartment::new().expect("COM");
  let _mf = super::super::MediaRuntime::new().expect("MF");
  let path = directory.join("intermediate.mp4");
  super::super::mux::write_fixture(
    &path,
    super::super::fixtures::media_sized(seconds, 512, 64),
    512,
    64,
  );
  path
}

fn leftovers(directory: &Path) -> Vec<String> {
  fs::read_dir(directory)
    .expect("directory")
    .map(|entry| {
      entry
        .expect("entry")
        .file_name()
        .to_string_lossy()
        .into_owned()
    })
    .filter(|name| name.ends_with(".partial"))
    .collect()
}

#[test]
fn a_recording_becomes_a_looping_gif_with_its_timing_size_and_picture() {
  let directory = tempfile::tempdir().expect("directory");
  let input = recording(directory.path(), 1);
  let output = directory.path().join("capture.gif");
  let report = encode(
    &input,
    &output,
    GifOptions {
      dither: Dither::Sierra24a,
    },
  )
  .expect("native GIF");
  assert_eq!((report.width, report.height), (512, 64));
  assert_eq!(report.decoded_frames, 60);
  // 60 FPS input: frames closer than the 2 cs minimum delay are coalesced, never shown late.
  assert_eq!(
    report.written_frames + report.unchanged_frames + report.coalesced_frames,
    60
  );
  assert!(report.coalesced_frames > 0);
  assert_eq!(report.duration_cs, 100);
  assert_eq!(report.bytes, fs::metadata(&output).expect("gif").len());
  assert!(leftovers(directory.path()).is_empty());

  let mut options = ::gif::DecodeOptions::new();
  options.set_color_output(::gif::ColorOutput::RGBA);
  let mut decoder = options
    .read_info(fs::File::open(&output).expect("open gif"))
    .expect("gif header");
  assert_eq!((decoder.width(), decoder.height()), (512, 64));
  let mut delays = 0u64;
  let mut frames = 0u64;
  let mut bright = 0u64;
  while let Some(frame) = decoder.read_next_frame().expect("frame") {
    delays += u64::from(frame.delay);
    assert!(
      u64::from(frame.delay) >= crate::gif::MIN_DELAY_CS,
      "browsers slow delays under 2 cs"
    );
    frames += 1;
    // The fixture alternates a 200/42 luma field; the first frame covers the whole picture.
    if frames == 1 {
      let centre = &frame.buffer[(32 * 512 + 256) * 4..(32 * 512 + 256) * 4 + 3];
      assert!(centre.iter().all(|c| !(50..=180).contains(c)), "{centre:?}");
    }
    if frame.width == 512 && frame.height >= 48 {
      bright += 1;
    }
  }
  assert_eq!(frames, report.written_frames);
  assert_eq!(delays, 100, "delays sum to the recording's length");
  assert!(
    bright > 1,
    "full-field changes are written as large rectangles"
  );
}

#[test]
fn every_dither_encodes_and_existing_or_broken_files_fail_without_leftovers() {
  let directory = tempfile::tempdir().expect("directory");
  let input = recording(directory.path(), 1);
  for (index, dither) in [
    Dither::None,
    Dither::Bayer { scale: 2 },
    Dither::FloydSteinberg,
  ]
  .into_iter()
  .enumerate()
  {
    let output = directory.path().join(format!("{index}.gif"));
    let report = encode(&input, &output, GifOptions { dither }).expect("dither");
    assert!(report.bytes > 0, "{dither:?}");
  }
  let existing = directory.path().join("0.gif");
  let before = fs::read(&existing).expect("existing");
  let error = encode(
    &input,
    &existing,
    GifOptions {
      dither: Dither::None,
    },
  )
  .expect_err("exists");
  assert_eq!(error.stage, "gif output");
  assert_eq!(fs::read(&existing).expect("kept"), before);

  let broken = directory.path().join("broken.mp4");
  let bytes = fs::read(&input).expect("input");
  fs::write(&broken, &bytes[..bytes.len() / 2]).expect("truncated copy");
  let output = directory.path().join("broken.gif");
  assert!(
    encode(
      &broken,
      &output,
      GifOptions {
        dither: Dither::None
      }
    )
    .is_err()
  );
  assert!(!output.exists());
  assert!(
    encode(
      &directory.path().join("absent.mp4"),
      &output,
      GifOptions {
        dither: Dither::None
      }
    )
    .is_err()
  );
  assert!(leftovers(directory.path()).is_empty());
}

#[test]
fn fidelity_follows_the_gif_timeline_and_detects_a_frozen_or_mismatched_gif() {
  let directory = tempfile::tempdir().expect("directory");
  let input = recording(directory.path(), 1);
  let output = directory.path().join("capture.gif");
  let report = encode(
    &input,
    &output,
    GifOptions {
      dither: Dither::Sierra24a,
    },
  )
  .expect("encode");
  let good = fidelity(&input, &output).expect("fidelity");
  assert_eq!(good.source_frames, 60);
  assert_eq!(good.gif_frames, report.written_frames);
  assert!(good.mean_psnr_db > 25.0, "{good:?}");

  // Negative control: the first picture held for the whole second.
  let palette = crate::gif::Palette::new(vec![[0, 0, 0], [255, 255, 255]]).expect("palette");
  let frozen = directory.path().join("frozen.gif");
  let mut writer = GifWriter::new(
    fs::File::create(&frozen).expect("frozen"),
    512,
    64,
    &palette,
  )
  .expect("writer");
  writer.push(&vec![0u8; 512 * 64], 0).expect("frame");
  writer.finish(10_000_000).expect("finish");
  let bad = fidelity(&input, &frozen).expect("frozen fidelity");
  assert!(
    bad.mean_psnr_db + 10.0 < good.mean_psnr_db,
    "{bad:?} vs {good:?}"
  );

  let small = directory.path().join("small.gif");
  let mut writer =
    GifWriter::new(fs::File::create(&small).expect("small"), 4, 4, &palette).expect("writer");
  writer.push(&[0u8; 16], 0).expect("frame");
  writer.finish(100_000).expect("finish");
  assert!(fidelity(&input, &small).is_err());
  assert!(fidelity(&input, &directory.path().join("absent.gif")).is_err());
}

#[test]
fn cancellation_in_either_pass_and_a_racing_destination_leave_no_partial_and_no_overwrite() {
  let directory = tempfile::tempdir().expect("directory");
  let input = recording(directory.path(), 1);
  let cancelled = || EngineError::new(ErrorKind::Cancelled, "test", "cancelled");
  // Frame 10 is in the palette pass; frame 70 is in the writing pass (60 frames per pass).
  for stop_at in [10, 70] {
    let output = directory.path().join(format!("cancel-{stop_at}.gif"));
    let mut frames = 0;
    let error = encode_with(
      &input,
      &output,
      GifOptions {
        dither: Dither::Sierra24a,
      },
      || {
        frames += 1;
        if frames == stop_at {
          return Err(cancelled());
        }
        Ok(())
      },
    )
    .expect_err("cancelled");
    assert_eq!(error.kind, ErrorKind::Cancelled, "{stop_at}");
    assert_eq!(frames, stop_at, "no frame decoded after cancellation");
    assert!(!output.exists());
    assert!(leftovers(directory.path()).is_empty(), "{stop_at}");
  }
  // Another writer creates the destination while encoding: it is kept, never replaced.
  let output = directory.path().join("raced.gif");
  let mut frames = 0;
  let error = encode_with(
    &input,
    &output,
    GifOptions {
      dither: Dither::None,
    },
    || {
      frames += 1;
      if frames == 100 {
        fs::write(&output, b"someone else's").expect("racing writer");
      }
      Ok(())
    },
  )
  .expect_err("destination appeared");
  assert_eq!(error.stage, "gif publish");
  assert_eq!(fs::read(&output).expect("kept"), b"someone else's");
  assert!(leftovers(directory.path()).is_empty());
}

#[test]
fn the_parallel_writing_pass_matches_the_one_thread_reference_byte_for_byte() {
  let directory = tempfile::tempdir().expect("directory");
  // Two seconds at 60 FPS: coalesced, unchanged and full-field frames all occur.
  let input = recording(directory.path(), 2);
  for (index, dither) in [
    Dither::None,
    Dither::Bayer { scale: 2 },
    Dither::FloydSteinberg,
    Dither::Sierra24a,
  ]
  .into_iter()
  .enumerate()
  {
    let reference = directory.path().join(format!("{index}-reference.gif"));
    let expected = encode_sequential(&input, &reference, GifOptions { dither }).expect("reference");
    let bytes = fs::read(&reference).expect("reference bytes");
    // One worker; a few; more than frames in flight; and the three-frame memory floor, where
    // every stage waits on the next (a deadlock would hang this test, not pass it).
    for (workers, memory) in [
      (1, pipeline::PIPELINE_BYTES),
      (3, pipeline::PIPELINE_BYTES),
      (16, pipeline::PIPELINE_BYTES),
      (4, 0),
    ] {
      let output = directory
        .path()
        .join(format!("{index}-{workers}-{memory}.gif"));
      let report = encode_tuned(
        &input,
        &output,
        GifOptions { dither },
        || Ok(()),
        (workers, memory),
      )
      .expect("parallel");
      assert!(
        fs::read(&output).expect("parallel bytes") == bytes,
        "{dither:?} on {workers} workers and {memory} bytes differs from the reference"
      );
      assert_eq!(GifReport { bytes: 0, ..report }, expected, "{dither:?}");
    }
  }
  assert!(leftovers(directory.path()).is_empty());
}

#[test]
fn cancelling_while_the_writing_pass_drains_leaves_no_partial() {
  let directory = tempfile::tempdir().expect("directory");
  let input = recording(directory.path(), 1);
  let output = directory.path().join("drain.gif");
  let mut calls = 0;
  // 60 checkpoints per decode pass; the next is the first check of the drain.
  let error = encode_with(
    &input,
    &output,
    GifOptions {
      dither: Dither::Sierra24a,
    },
    || {
      calls += 1;
      if calls == 121 {
        return Err(EngineError::new(ErrorKind::Cancelled, "test", "drain"));
      }
      Ok(())
    },
  )
  .expect_err("cancelled while draining");
  assert_eq!(
    (error.kind, error.reason.as_str()),
    (ErrorKind::Cancelled, "drain")
  );
  assert_eq!(calls, 121);
  assert!(!output.exists());
  assert!(leftovers(directory.path()).is_empty());
}
