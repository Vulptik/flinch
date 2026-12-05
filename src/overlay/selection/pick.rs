//! The Color Picker's input: its keys and the pixel a pick returns. Platform-free.

use super::Selection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickKey {
  Pick,
  Cancel,
  /// Move the pointer by this many physical pixels.
  Nudge(i32, i32),
}

/// The Color Picker's keys: Enter or Space picks, Esc cancels, arrows move the pointer one
/// pixel, or ten with Shift. Everything else, including the magnifier toggle, does nothing.
pub(crate) fn pick_key(vk: u32, shift: bool) -> Option<PickKey> {
  const VK_RETURN: u32 = 0x0D;
  const VK_ESCAPE: u32 = 0x1B;
  const VK_SPACE: u32 = 0x20;
  const VK_LEFT: u32 = 0x25;
  const VK_UP: u32 = 0x26;
  const VK_RIGHT: u32 = 0x27;
  const VK_DOWN: u32 = 0x28;
  let step = if shift { 10 } else { 1 };
  match vk {
    VK_RETURN | VK_SPACE => Some(PickKey::Pick),
    VK_ESCAPE => Some(PickKey::Cancel),
    VK_LEFT => Some(PickKey::Nudge(-step, 0)),
    VK_RIGHT => Some(PickKey::Nudge(step, 0)),
    VK_UP => Some(PickKey::Nudge(0, -step)),
    VK_DOWN => Some(PickKey::Nudge(0, step)),
    _ => None,
  }
}

/// The capture pixel containing `pointer`, kept inside the capture.
pub(crate) fn picked_pixel(pointer: (f64, f64), width: i32, height: i32) -> Selection {
  let clamp =
    |value: f64, size: i32| (value.floor() as i64).clamp(0, i64::from(size.max(1) - 1)) as u32;
  Selection {
    x: clamp(pointer.0, width),
    y: clamp(pointer.1, height),
    width: 1,
    height: 1,
    source_app: None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn picker_keys_pick_cancel_and_nudge_one_or_ten_pixels() {
    assert_eq!(pick_key(0x0D, false), Some(PickKey::Pick));
    assert_eq!(pick_key(0x20, true), Some(PickKey::Pick));
    assert_eq!(pick_key(0x1B, false), Some(PickKey::Cancel));
    assert_eq!(pick_key(0x25, false), Some(PickKey::Nudge(-1, 0)));
    assert_eq!(pick_key(0x27, true), Some(PickKey::Nudge(10, 0)));
    assert_eq!(pick_key(0x26, true), Some(PickKey::Nudge(0, -10)));
    assert_eq!(pick_key(0x28, false), Some(PickKey::Nudge(0, 1)));
    assert_eq!(pick_key(0x4D, false), None, "no magnifier toggle");
    assert_eq!(pick_key(0x41, false), None);
  }
}
