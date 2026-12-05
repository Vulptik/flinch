#![allow(clippy::expect_used)] // Test fixtures only; production remains deny.
use super::*;

/// One scripted read: (changed, Option<(pts, duration)>, display size after).
type ScriptStep = (bool, Option<(i64, i64)>, (u32, u32));
/// A decoded-frame script.
struct Scripted {
  steps: std::collections::VecDeque<ScriptStep>,
  display: (u32, u32),
}
impl Source for Scripted {
  fn geometry(&mut self) -> Result<Geometry> {
    Ok(Geometry {
      #[cfg(windows)]
      width: 16,
      height: 16,
      stride: 16,
      display: self.display,
    })
  }
  fn next(&mut self) -> Result<Step> {
    let (changed, sample, display) = self
      .steps
      .pop_front()
      .ok_or_else(|| EngineError::protocol("script exhausted"))?;
    self.display = display;
    Ok(Step {
      finished: self.steps.is_empty(),
      changed,
      sample: sample.map(|(pts, duration)| (pts, duration, vec![16u8; 16 * 24])),
    })
  }
}
fn scripted(steps: &[ScriptStep]) -> Scripted {
  Scripted {
    steps: steps.iter().copied().collect(),
    display: (16, 16),
  }
}
fn run(source: &mut Scripted, limit: u64) -> (Result<u64>, Vec<(u64, u64)>) {
  let mut frames = Vec::new();
  let result = decode_from(
    source,
    Instant::now() + Duration::from_secs(10),
    limit,
    |frame| {
      frames.push((frame.pts, frame.first));
      Ok(())
    },
  );
  (result, frames)
}

#[test]
fn decoded_timing_and_size_are_checked_before_any_frame_reaches_the_encoder() {
  const S: (u32, u32) = (16, 16);
  // A good stream, including a renegotiated (padded) type with the same displayed size.
  let (end, frames) = run(
    &mut scripted(&[
      (false, Some((1000, 333_333)), S),
      (true, Some((334_333, 333_333)), S),
      (false, None, S),
    ]),
    10,
  );
  assert_eq!(end.expect("good stream"), 667_666);
  assert_eq!(
    frames,
    vec![(1000, 1000), (334_333, 1000)],
    "time counts from the first frame"
  );

  for (name, steps, expected) in [
    (
      "size change",
      vec![(false, Some((0, 10)), S), (true, Some((10, 10)), (32, 16))],
      "size changed",
    ),
    (
      "repeated time",
      vec![(false, Some((0, 10)), S), (false, Some((0, 10)), S)],
      "not increasing",
    ),
    (
      "backwards",
      vec![(false, Some((20, 10)), S), (false, Some((10, 10)), S)],
      "not increasing",
    ),
    (
      "negative time",
      vec![(false, Some((-1, 10)), S)],
      "not increasing",
    ),
    (
      "zero duration",
      vec![(false, Some((0, 0)), S)],
      "not increasing",
    ),
  ] {
    let (result, frames) = run(&mut scripted(&steps), 10);
    let error = result.expect_err(name);
    assert!(error.to_string().contains(expected), "{name}: {error}");
    // The failing frame is never handed on.
    assert_eq!(frames.len(), steps.len() - 1, "{name}");
  }
}

/// A decoder whose own clock runs backwards, dated by container position like `MediaSource`.
struct ReversedDecoder {
  decoder_times: std::collections::VecDeque<i64>,
  clock: ContainerClock,
}
impl Source for ReversedDecoder {
  fn geometry(&mut self) -> Result<Geometry> {
    Ok(Geometry {
      #[cfg(windows)]
      width: 16,
      height: 16,
      stride: 16,
      display: (16, 16),
    })
  }
  fn next(&mut self) -> Result<Step> {
    let decoded = self.decoder_times.pop_front();
    let finished = self.decoder_times.is_empty();
    let sample = match decoded {
      Some(_ignored_decoder_time) => {
        let (pts, duration) = self.clock.date()?;
        Some((pts, duration, vec![16u8; 16 * 24]))
      },
      None => None,
    };
    if finished {
      self.clock.finish()?;
    }
    Ok(Step {
      finished,
      changed: false,
      sample,
    })
  }
}
#[test]
fn decoded_frames_take_container_times_when_the_decoder_clock_reverses() {
  // Regression: Media Foundation reported backwards video times for an exact container;
  // GIF conversion refused such recordings as "not increasing".
  let clock = || ContainerClock {
    starts: vec![0, 166_667, 333_333],
    end: 500_000,
    next: 0,
  };
  let mut source = ReversedDecoder {
    decoder_times: [0, 333_333, 166_667].into(),
    clock: clock(),
  };
  let mut frames = Vec::new();
  let end = decode_from(
    &mut source,
    Instant::now() + Duration::from_secs(10),
    10,
    |frame| {
      frames.push(frame.pts);
      Ok(())
    },
  )
  .expect("container-dated decode");
  assert_eq!(frames, [0, 166_667, 333_333]);
  assert_eq!(end, 500_000);

  // More decoded frames than samples, or fewer, are explicit errors.
  let mut extra = clock();
  for _ in 0..3 {
    extra.date().expect("container sample");
  }
  assert!(extra.date().is_err());
  let mut short = clock();
  short.date().expect("first");
  assert!(short.finish().is_err());
}

#[test]
fn decoding_is_bounded_by_its_frame_limit_and_its_deadline() {
  let steps: Vec<_> = (0..5)
    .map(|i| (false, Some((i * 10, 10)), (16, 16)))
    .collect();
  let (result, frames) = run(&mut scripted(&steps), 2);
  let error = result.expect_err("over the limit");
  assert_eq!(error.kind, ErrorKind::Capability);
  assert_eq!(frames.len(), 3, "limit + 1 reads, then refusal");

  let mut source = scripted(&steps);
  let expired = Instant::now()
    .checked_sub(Duration::from_millis(1))
    .expect("past instant");
  let error = decode_from(&mut source, expired, 10, |_| Ok(())).expect_err("deadline");
  assert_eq!(error.kind, ErrorKind::Timeout);
  assert_eq!(source.steps.len(), 5, "nothing is read after the deadline");

  // A recording that ends without frames reports zero length rather than inventing one.
  let (end, frames) = run(&mut scripted(&[(false, None, (16, 16))]), 10);
  assert_eq!((end.expect("empty"), frames.len()), (0, 0));
  // Source failures surface unchanged.
  let (result, _) = run(&mut scripted(&[]), 10);
  assert!(
    result
      .expect_err("exhausted")
      .to_string()
      .contains("script exhausted")
  );
}
