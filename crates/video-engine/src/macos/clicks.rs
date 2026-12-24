//! The mouse for click highlights on macOS (`crate::software::clicks` draws them): the buttons, how
//! many presses the system has counted and the pointer, from the CoreGraphics event source state,
//! which needs no permission and no event tap.

use crate::software::clicks::{ClickLayer, Sample};
use objc2_core_graphics::{
  CGDisplayBounds, CGEvent, CGEventSource, CGEventSourceStateID, CGEventType, CGMouseButton,
};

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

/// The click highlights for display `id`, recorded at `size` pixels.
pub(crate) fn layer(id: u32, size: (u32, u32)) -> ClickLayer {
  let bounds = CGDisplayBounds(id);
  let scale = if bounds.size.width > 0.0 {
    f64::from(size.0) / bounds.size.width
  } else {
    1.0
  };
  ClickLayer::new((bounds.origin.x, bounds.origin.y), scale, scale, sample)
}
