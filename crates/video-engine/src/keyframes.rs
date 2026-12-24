//! When a recording starts a fresh full picture.
//!
//! Players seek by decoding from the keyframe before the target, so distant keyframes make
//! scrubbing lag. But a keyframe stores the whole picture again: every two seconds, that cost text
//! and UI recordings about 60% of their size, and moving footage about 1%. So a recording takes
//! one at least every `KEYFRAME_SECONDS`, and earlier ones only where they are cheap beside the
//! motion they follow.
use crate::types::keyframe_interval;

/// Shortest time between keyframes, in seconds, however much moves.
const SHORTEST_SECONDS: u32 = 2;
/// An early keyframe waits until the pictures since the last one take this many times its bytes,
/// so early keyframes add at most a sixteenth (6%) to a recording. Measured at two seconds,
/// keyframes were 2–3% of video and game bytes, 24–42% of scrolling and 73–77% of text and UI.
const EARNED: u64 = 16;

/// Which keyframes a recording forces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keyframes {
  /// Every `KEYFRAME_SECONDS`, and earlier while moving footage hides their cost.
  #[default]
  Adaptive,
  /// Only every so many seconds, to measure against.
  Every(u32),
}

/// Decides each frame slot's keyframe from the sizes of the pictures encoded so far.
#[derive(Clone, Debug)]
pub(crate) struct KeyframePacer {
  /// Slots from one fixed boundary to the next.
  longest: u64,
  /// Slots before an early keyframe is considered; `None` never takes one.
  shortest: Option<u64>,
  /// The slot of the last keyframe the encoder accepted.
  last: Option<u64>,
  keyframe_bytes: u64,
  /// Bytes of the pictures encoded since that keyframe.
  since_bytes: u64,
}
impl KeyframePacer {
  pub fn new(fps: u32, keyframes: Keyframes) -> Self {
    let (longest, shortest) = match keyframes {
      Keyframes::Adaptive => (
        keyframe_interval(fps),
        Some(u64::from(fps.saturating_mul(SHORTEST_SECONDS))),
      ),
      Keyframes::Every(seconds) => (fps.saturating_mul(seconds), None),
    };
    Self {
      longest: u64::from(longest.max(1)),
      shortest,
      last: None,
      keyframe_bytes: 0,
      since_bytes: 0,
    }
  }
  /// Whether the picture in `slot` starts afresh. The fixed boundaries stay on their grid whatever
  /// came early, so no encoder reaches its own period (`keyframe_interval`) and inserts one. The
  /// first picture past a boundary takes it, also when the boundary's own slot was lost. An early
  /// one is not worth it when the next boundary is closer than `shortest`.
  pub fn due(&self, slot: u64) -> bool {
    let Some(last) = self.last else {
      return true;
    };
    slot / self.longest != last / self.longest
      || self.shortest.is_some_and(|shortest| {
        slot.saturating_sub(last) >= shortest
          && self.longest - slot % self.longest >= shortest
          && self.keyframe_bytes > 0
          && self.since_bytes >= self.keyframe_bytes.saturating_mul(EARNED)
      })
  }
  /// The encoder accepted `slot` as a keyframe.
  pub fn submitted(&mut self, slot: u64) {
    self.last = Some(slot);
  }
  /// A picture came out of the encoder, in order.
  pub fn encoded(&mut self, keyframe: bool, bytes: u64) {
    if keyframe {
      self.keyframe_bytes = bytes;
      self.since_bytes = 0;
    } else {
      self.since_bytes = self.since_bytes.saturating_add(bytes);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::types::{KEYFRAME_SECONDS, SUPPORTED_FPS};

  /// Keyframe slots of `seconds` at `fps`, with every other picture `bytes(slot)` long. Packets
  /// come out `delay` slots after they went in.
  fn keys(
    pacer: &mut KeyframePacer,
    slots: std::ops::Range<u64>,
    keyframe_bytes: u64,
    delay: usize,
    bytes: impl Fn(u64) -> u64,
  ) -> Vec<u64> {
    let mut encoder = std::collections::VecDeque::new();
    let mut keys = Vec::new();
    for slot in slots {
      let key = pacer.due(slot);
      if key {
        pacer.submitted(slot);
        keys.push(slot);
      }
      encoder.push_back((key, if key { keyframe_bytes } else { bytes(slot) }));
      if encoder.len() > delay
        && let Some((key, bytes)) = encoder.pop_front()
      {
        pacer.encoded(key, bytes);
      }
    }
    keys
  }

  #[test]
  fn moving_footage_gets_a_keyframe_every_two_seconds_and_still_pictures_every_ten() {
    for fps in SUPPORTED_FPS {
      let second = u64::from(fps);
      let mut game = KeyframePacer::new(fps, Keyframes::Adaptive);
      let moving = keys(&mut game, 0..second * 21, 400_000, 4, |_| 400_000);
      let expected: Vec<u64> = (0..=10).map(|index| index * 2 * second).collect();
      assert_eq!(moving, expected, "{fps} FPS");
      let mut desktop = KeyframePacer::new(fps, Keyframes::Adaptive);
      let still = keys(&mut desktop, 0..second * 21, 400_000, 4, |_| 120);
      assert_eq!(still, [0, 10 * second, 20 * second], "{fps} FPS");
    }
  }

  #[test]
  fn early_keyframes_never_add_more_than_a_sixteenth() {
    // Every amount of motion, from a still page to footage far heavier than its keyframes.
    let keyframe = 300_000u64;
    for bytes in [0u64, 500, 5_000, 20_000, 40_000, 80_000, 150_000, 1_000_000] {
      let mut pacer = KeyframePacer::new(30, Keyframes::Adaptive);
      let slots = 30 * 120;
      let taken = keys(&mut pacer, 0..slots, keyframe, 3, |_| bytes).len() as u64;
      let fixed = slots.div_ceil(u64::from(KEYFRAME_SECONDS) * 30);
      assert!(taken >= fixed);
      let early = (taken - fixed) * keyframe;
      let rest = (slots - taken) * bytes;
      assert!(early * EARNED <= rest, "{bytes}: {early} over {rest}");
    }
  }

  #[test]
  fn footage_that_starts_moving_takes_its_keyframe_once_the_motion_has_earned_it() {
    let mut pacer = KeyframePacer::new(30, Keyframes::Adaptive);
    // Still for five seconds, then heavy: 16 pictures as large as the keyframe earn the next.
    let keys = keys(&mut pacer, 0..310, 100_000, 0, |slot| {
      if slot < 150 { 0 } else { 100_000 }
    });
    // The one due at 286 is left to the boundary at 300.
    assert_eq!(keys, [0, 166, 226, 300]);
  }

  #[test]
  fn a_lost_boundary_slot_passes_its_keyframe_to_the_next_picture() {
    // Regression: only the boundary's exact slot was forced, so losing it left twenty seconds
    // without a keyframe.
    let mut pacer = KeyframePacer::new(30, Keyframes::Adaptive);
    assert!(pacer.due(0));
    pacer.submitted(0);
    assert!(!pacer.due(299));
    assert!(
      pacer.due(300),
      "refused by a busy encoder, so not submitted"
    );
    assert!(pacer.due(303));
    pacer.submitted(303);
    assert!(!pacer.due(304));
    assert!(pacer.due(600), "and the grid stays where it was");
  }

  #[test]
  fn a_fixed_period_ignores_what_moves() {
    let mut pacer = KeyframePacer::new(30, Keyframes::Every(4));
    let keys = keys(&mut pacer, 0..300, 1_000, 0, |_| 1_000_000);
    assert_eq!(keys, [0, 120, 240]);
  }
}
