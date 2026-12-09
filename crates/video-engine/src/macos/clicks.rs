//! Click highlights on macOS, as the Windows recorder draws them (`crate::clicks` decides the
//! marks): each tick samples the mouse buttons, how many presses the system has counted and the
//! pointer, from the CoreGraphics event source state, which needs no permission and no event tap.
//! The marks are blended into a copy of the frame on the CPU (`Frames::marked`), so the desktop
//! cache keeps the screen's own pixels.

use crate::Result;
use crate::clicks::{Clicks, Mark};
use crate::recorder::ClickOverlay;
use crate::software::frames::{Frames, Plane};
use objc2_core_graphics::{
  CGDisplayBounds, CGEvent, CGEventSource, CGEventSourceStateID, CGEventType, CGMouseButton,
};

/// One sample: buttons down (left, right), presses counted, and the pointer in global points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sample {
  pub(crate) down: [bool; 2],
  pub(crate) presses: [u32; 2],
  pub(crate) pointer: (f64, f64),
}

fn sample() -> Sample {
  let state = CGEventSourceStateID::CombinedSessionState;
  let location = CGEvent::new(None).map_or_else(
    || objc2_core_foundation::CGPoint::new(0.0, 0.0),
    |event| CGEvent::location(Some(&event)),
  );
  Sample {
    down: [
      CGEventSource::button_state(state, CGMouseButton::Left),
      CGEventSource::button_state(state, CGMouseButton::Right),
    ],
    presses: [
      CGEventSource::counter_for_event_type(state, CGEventType::LeftMouseDown),
      CGEventSource::counter_for_event_type(state, CGEventType::RightMouseDown),
    ],
    pointer: (location.x, location.y),
  }
}

/// Click highlights for one session: the tracker, and where the recorded display sits.
pub(crate) struct ClickLayer {
  tracker: Clicks,
  /// The display's top-left in global points.
  origin: (f64, f64),
  /// Recorded pixels per point.
  scale: f64,
  /// The press counts at the last sample; `None` before the first.
  presses: Option<[u32; 2]>,
  /// The last converted frame showed marks, so the next one must be converted to remove them.
  shown: bool,
  read: fn() -> Sample,
}

impl ClickLayer {
  /// The layer for display `id`, recorded at `size` pixels.
  pub(crate) fn new(id: u32, size: (u32, u32)) -> Self {
    let bounds = CGDisplayBounds(id);
    let scale = if bounds.size.width > 0.0 {
      f64::from(size.0) / bounds.size.width
    } else {
      1.0
    };
    Self::with_reader((bounds.origin.x, bounds.origin.y), scale, sample)
  }

  fn with_reader(origin: (f64, f64), scale: f64, read: fn() -> Sample) -> Self {
    Self {
      tracker: Clicks::new(scale as f32),
      origin,
      scale,
      presses: None,
      shown: false,
      read,
    }
  }
}

impl ClickOverlay<Frames> for ClickLayer {
  /// One recording tick at `now`. True when the frame must be converted again: marks show now,
  /// or showed in the last converted frame.
  fn tick(&mut self, now: u64) -> bool {
    let sample = (self.read)();
    // A press since the last sample shows in the system's count, so a click shorter than a tick
    // still starts a ring.
    let pressed = match self.presses {
      Some(before) => [
        sample.presses[0] != before[0],
        sample.presses[1] != before[1],
      ],
      None => [false, false],
    };
    self.presses = Some(sample.presses);
    let pointer = (
      ((sample.pointer.0 - self.origin.0) * self.scale) as f32,
      ((sample.pointer.1 - self.origin.1) * self.scale) as f32,
    );
    self.tracker.sample(now, sample.down, pressed, pointer);
    self.tracker.active(now) || self.shown
  }

  /// Paused: nothing pressed meanwhile is drawn, and a button still held on resume is no click.
  fn pause(&mut self) {
    self.tracker.reset();
    self.presses = None;
  }

  fn paint<'a>(&mut self, gpu: &'a Frames, source: &'a Plane, now: u64) -> Result<&'a Plane> {
    let marks = self.tracker.marks(now);
    self.shown = !marks.is_empty();
    if marks.is_empty() {
      return Ok(source);
    }
    Ok(gpu.marked(source, &marks))
  }
}

/// Blends `marks` into BGRA `pixels` of `width` x `height`, `stride` bytes a row: anti-aliased
/// rings and dots in straight color over the opaque screen.
pub(crate) fn blend(pixels: &mut [u8], stride: usize, width: u32, height: u32, marks: &[Mark]) {
  for mark in marks {
    let reach = mark.radius + mark.thickness / 2.0 + 1.0;
    let left = (mark.x - reach).floor().max(0.0) as u32;
    let top = (mark.y - reach).floor().max(0.0) as u32;
    let right = ((mark.x + reach).ceil().max(0.0) as u32).min(width);
    let bottom = ((mark.y + reach).ceil().max(0.0) as u32).min(height);
    for y in top..bottom {
      for x in left..right {
        let dx = x as f32 + 0.5 - mark.x;
        let dy = y as f32 + 0.5 - mark.y;
        let distance = (dx * dx + dy * dy).sqrt();
        let coverage = if mark.thickness > 0.0 {
          mark.thickness / 2.0 + 0.5 - (distance - mark.radius).abs()
        } else {
          mark.radius + 0.5 - distance
        }
        .clamp(0.0, 1.0);
        let alpha = coverage * mark.alpha;
        if alpha <= 0.0 {
          continue;
        }
        let at = y as usize * stride + x as usize * 4;
        let Some(pixel) = pixels.get_mut(at..at + 3) else {
          continue;
        };
        // BGRA: blue, green, red.
        for (channel, color) in pixel
          .iter_mut()
          .zip([mark.color[2], mark.color[1], mark.color[0]])
        {
          let value = f32::from(*channel) / 255.0;
          *channel = ((value + (color - value) * alpha) * 255.0).round() as u8;
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const MS: u64 = 10_000;

  fn idle() -> Sample {
    Sample {
      down: [false, false],
      presses: [5, 2],
      pointer: (110.0, 220.0),
    }
  }

  fn clicked() -> Sample {
    Sample {
      presses: [6, 2],
      ..idle()
    }
  }

  #[test]
  fn a_click_between_ticks_starts_a_ring_at_the_pointer_in_recorded_pixels() {
    let mut layer = ClickLayer::with_reader((100.0, 200.0), 2.0, idle);
    assert!(!layer.tick(0), "the first sample is no click");
    layer.read = clicked;
    assert!(layer.tick(10 * MS));
    let marks = layer.tracker.marks(10 * MS);
    assert_eq!(marks.len(), 1);
    assert_eq!((marks[0].x, marks[0].y), (20.0, 40.0));
  }

  #[test]
  fn a_press_counted_before_a_pause_is_no_click_after_it() {
    let mut layer = ClickLayer::with_reader((0.0, 0.0), 1.0, idle);
    layer.tick(0);
    layer.pause();
    layer.read = clicked;
    assert!(!layer.tick(10 * MS));
  }

  #[test]
  fn a_dot_colors_its_center_and_leaves_far_pixels_alone() {
    let (width, height) = (20, 20);
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    blend(
      &mut pixels,
      width as usize * 4,
      width,
      height,
      &[Mark {
        x: 10.0,
        y: 10.0,
        radius: 4.0,
        thickness: 0.0,
        color: [1.0, 0.0, 0.0],
        alpha: 1.0,
      }],
    );
    let at = |x: usize, y: usize| &pixels[(y * width as usize + x) * 4..][..3];
    assert_eq!(at(10, 10), [0, 0, 255], "red in BGRA order");
    assert_eq!(at(0, 0), [0, 0, 0]);
  }
}
